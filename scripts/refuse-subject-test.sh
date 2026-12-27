#!/usr/bin/env bash
# shellcheck disable=SC1091,SC2015,SC2016  # sourced libs are not followed; "cond && ok || bad" is the suites' idiom (ok never fails); JS and JSON literals hold $
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# What "restactd subject refuse NAME" does on a running server, and that "allow" undoes it (ADR-0225). In-process and
# under RESTACT_ISOLATION=process, on a filesystem data directory, with HS256, OIDC and trusted-header sign-in, delegation,
# /mcp, webhook verification and the JS runner. The command itself is host/tests/admin_durable/subject_2699.rs.
#
#   sign-in       each kind of credential gets the 401 of an invalid one on its own path, never a step down to anonymous
#   delegation    a grant that names a refused subject or actor is as good as revoked, and still binds its actor
#   registrations a firing is an "error" "unavailable", costs no quota, and is not made up later
#   hooks         not fired; the write succeeds
#   owner-run     503 unavailable with one fixed sentence: direct, composed, accessor, webhook
#   installed     what an agent installed under a grant stops with either of its two names
#   streams       the subject's open stream ends, nobody else's
#   running       what began before the refusal finishes, what began during it stays refused
#   kept          nothing is deleted, ordinary verbs go on
#   list faults   a damaged, unreadable or vanished list keeps the refusals
#
# Three kinds of check: ctl holds with no refusal; during needs one in force; back needs one lifted. The last two fail
# at once when the command did not take effect, so a check never passes because nothing was refused.
#
# RESTACT_REFUSE_PG_ONLY=1 (scripts/postgres-test.sh, with RESTACT_DATABASE_URL and a postgres build) runs the cells the
# store takes part in against PostgreSQL, and two servers behind one command (the second on RESTACT_TEST_PORT + 1).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
for t in openssl jq python3; do command -v "$t" >/dev/null 2>&1 || { echo "this test needs $t" >&2; exit 2; }; done

BIN=./target/debug/restactd
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
if [ ! -f "$JS_RUNNER" ]; then
  [ "${RESTACT_REQUIRE_JS:-}" = 1 ] && { echo "JS runner not built but RESTACT_REQUIRE_JS=1" >&2; exit 1; }
  echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0
fi
[ -x "$BIN" ] || { echo "build first: cargo build -p restactd" >&2; exit 1; }
PG_URL="${RESTACT_DATABASE_URL:-}"; unset RESTACT_DATABASE_URL
PG_ONLY="${RESTACT_REFUSE_PG_ONLY:-}"
[ -n "$PG_ONLY" ] && [ -z "$PG_URL" ] && { echo "RESTACT_REFUSE_PG_ONLY needs RESTACT_DATABASE_URL" >&2; exit 2; }
PORT2="${RESTACT_TEST_PORT_B:-$((RESTACT_TEST_PORT + 1))}"
[ -z "$PG_ONLY" ] || test_host_preflight "$PORT2" 'restactd*' RESTACT_TEST_PORT_B

B1=localhost:$RESTACT_TEST_PORT; B2=localhost:$PORT2; B=$B1
WALL=wall_ms=30000
# A verb that spins until it is released must outlast its cell on fuel as well as on the clock.
SPIN=fuel=100000000000
PASS=0; FAIL=0; HOST=; HOST2=; JWKS=; DATA=; SECFILE=; BG=()
run_dir_init refuse-subject; LOG="$RUN_DIR/host.log"
HDR="$RUN_DIR/resp.hdr"; BODYF="$RUN_DIR/resp.body"; MAXT=30
SECRET="refuse-subject-test-$$-$(openssl rand -hex 16)"
WRONG="refuse-subject-other-$$-$(openssl rand -hex 16)"
HOOKKEY="refuse-subject-hook-$$-$(openssl rand -hex 16)"
D5="a verb in this request runs as its owner, and this server runs nothing as that owner now"
JA='Content-Type: application/json'; JS='Content-Type: text/javascript'
FORM='Content-Type: application/x-www-form-urlencoded'

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

stop_host() {
  local h; for h in "$HOST" "$HOST2"; do [ -n "$h" ] && { kill "$h" 2>/dev/null; wait "$h" 2>/dev/null; }; done
  HOST=; HOST2=
}
cleanup() {
  local rc=$? j
  for j in ${BG[@]+"${BG[@]}"} $JWKS; do kill "$j" 2>/dev/null; done
  stop_host; test_host_kill_port
  [ -n "$DATA" ] && rm -rf "$DATA"
  run_dir_finish "$rc"
}
trap cleanup EXIT

# ---- credentials --------------------------------------------------------------------------------------------------
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
claims() { printf '{"sub":"%s","iss":"https://issuer.refuse.test/","aud":"refuse-subject-test","exp":%s}' "$1" "$(( $(date +%s) + 3600 ))" | b64url; }
mint() { # SUBJECT [KEY]
  local h p; h=$(printf '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '{"sub":"%s","exp":%s}' "$1" "$(( $(date +%s) + 3600 ))" | b64url)
  printf '%s.%s.%s' "$h" "$p" "$(printf '%s.%s' "$h" "$p" | openssl dgst -sha256 -hmac "${2:-$SECRET}" -binary | b64url)"
}
mint_oidc() { # SUBJECT KEYFILE
  local h p; h=$(printf '{"alg":"RS256","typ":"JWT","kid":"refuse-1"}' | b64url); p=$(claims "$1")
  printf '%s.%s.%s' "$h" "$p" "$(printf '%s.%s' "$h" "$p" | openssl dgst -sha256 -sign "$2" -binary | b64url)"
}
bearer() { [ -n "$1" ] && printf 'Authorization: Bearer %s' "$1" || printf 'X-None: 1'; }

OIDC=()
start_jwks() {
  local d="$RUN_DIR/jwks" n port; mkdir -p "$d"
  openssl genrsa -out "$RUN_DIR/oidc.key" 2048 2>/dev/null; openssl genrsa -out "$RUN_DIR/oidc-other.key" 2048 2>/dev/null
  n="$(openssl rsa -in "$RUN_DIR/oidc.key" -noout -modulus 2>/dev/null | sed 's/^Modulus=//' | python3 -c 'import sys,base64; print(base64.urlsafe_b64encode(bytes.fromhex(sys.stdin.read().strip())).rstrip(b"=").decode())')"
  printf '{"keys":[{"kty":"RSA","kid":"refuse-1","alg":"RS256","use":"sig","n":"%s","e":"AQAB"}]}' "$n" >"$d/jwks"
  python3 -u -m http.server 0 --bind 127.0.0.1 -d "$d" >"$RUN_DIR/jwks.log" 2>&1 &
  JWKS=$!
  for _ in $(seq 1 100); do
    port="$(sed -n 's/^Serving HTTP on .* port \([0-9]*\) .*/\1/p' "$RUN_DIR/jwks.log")"
    [ -n "$port" ] && curl -sf "127.0.0.1:$port/jwks" >/dev/null 2>&1 && break
    sleep 0.1; port=
  done
  [ -n "$port" ] || { echo "the JWKS server did not start" >&2; exit 2; }
  OIDC=(RESTACT_OIDC_ISSUER=https://issuer.refuse.test/ RESTACT_OIDC_JWKS_URL="http://127.0.0.1:$port/jwks" RESTACT_OIDC_AUDIENCE=refuse-subject-test)
}

# ---- hosts -------------------------------------------------------------------------------------------------------
STORE=()   # what names the store, for the servers and the command alike
launch() { # BIND LOG [KEY=VAL...] -> LAUNCHED
  local bind="$1" log="$2"; shift 2
  env RESTACT_BIND="$bind" RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" "${OIDC[@]}" \
    RESTACT_TRUSTED_IDENTITY_HEADER=X-Test-User RESTACT_MCP=1 RESTACT_JS_RUNNER_WASM="$JS_RUNNER" \
    RESTACT_VERB_HTTP_HANDLERS=on RESTACT_WEBHOOK_VERIFICATION=on RESTACT_SECRETS_URL="file:$SECFILE" \
    RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 RESTACT_SUB_MIN_GAP_MS=1 \
    "${STORE[@]}" "$@" "$BIN" >"$log" 2>&1 &
  LAUNCHED=$!
}
await_host() { # BASE PID
  for _ in $(seq 1 600); do curl -sf "$1/healthz" >/dev/null 2>&1 && return 0; kill -0 "$2" 2>/dev/null || break; sleep 0.1; done
  bad "the host on $1 did not start (see $RUN_DIR)"; return 1
}
fresh_data() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-refuse.XXXXXX")"
  mkdir "$DATA/sec" "$DATA/d"; chmod 700 "$DATA/sec"; SECFILE="$DATA/sec/secrets.json"; printf '{}' >"$SECFILE"; chmod 600 "$SECFILE"
  if [ -n "$PG_ONLY" ]; then STORE=(RESTACT_DATABASE_URL="$PG_URL"); else STORE=(RESTACT_DATA_DIR="$DATA/d"); fi
}
start_host() { fresh_data; restart_host "$@"; }   # [KEY=VAL...]: a new data directory
restart_host() { # [KEY=VAL...]: the same store
  stop_host; B=$B1; MAXT=30
  launch "127.0.0.1:$RESTACT_TEST_PORT" "$LOG" "$@"; HOST=$LAUNCHED; test_host_adopt "$HOST"
  await_host "$B1" "$HOST"
}

# ---- the command, and the three kinds of check -------------------------------------------------------------------
IN=0; LIFTED=0
# until_true CMD...: up to 10 s. The one wait of the suite; it is reached only when what it waits for can happen.
until_true() {
  local end=$(( $(mono_ms) + 10000 ))
  while :; do "$@" && return 0; [ "$(mono_ms)" -ge "$end" ] && return 1; sleep 0.2; done
}
seen() { printf 'last answer %s %s' "${ST:-none}" "${BODY:0:200}"; }
subject() { env "${STORE[@]}" timeout 40 "$BIN" subject "$@" >"$RUN_DIR/cmd.out" 2>&1; }
refuse() { # NAME PROBE...: in force once the running server shows it
  local name="$1" rc; shift; IN=0; LIFTED=0
  subject refuse "$name"; rc=$?
  [ "$rc" = 0 ] || { bad "restactd subject refuse $name -> exit $rc: $(head -n 1 "$RUN_DIR/cmd.out" | cut -c1-160)"; return 1; }
  until_true "$@" && { IN=1; ok "refused $name, and the server applies it"; return 0; }
  bad "refused $name, and the server still does not apply it after 10 s ($(seen))"; return 1
}
allow() { # NAME PROBE...
  local name="$1" rc was=$IN; shift; IN=0; LIFTED=0
  subject allow "$name"; rc=$?
  [ "$rc" = 0 ] || { bad "restactd subject allow $name -> exit $rc: $(head -n 1 "$RUN_DIR/cmd.out" | cut -c1-160)"; return 1; }
  [ "$was" = 1 ] || { bad "allow $name: there was no refusal in force to lift"; return 1; }
  until_true "$@" && { LIFTED=1; ok "allowed $name, and the server applies it"; return 0; }
  bad "allowed $name, and the server still refuses it after 10 s ($(seen))"; return 1
}
ctl()    { local l="$1"; shift; until_true "$@" && ok "control: $l" || bad "control: $l ($(seen))"; }
during() { local l="$1"; shift; [ "$IN" = 1 ] || { bad "refused: $l (no refusal in force)"; return 1; }
           until_true "$@" && ok "refused: $l" || bad "refused: $l ($(seen))"; }
back()   { local l="$1"; shift; [ "$LIFTED" = 1 ] || { bad "allowed again: $l (no refusal was lifted)"; return 1; }
           until_true "$@" && ok "allowed again: $l" || bad "allowed again: $l ($(seen))"; }

# ---- requests ----------------------------------------------------------------------------------------------------
req() { ST="$(curl -gs --max-time "$MAXT" -o "$BODYF" -D "$HDR" -w '%{http_code}' "$@")"; BODY="$(cat "$BODYF" 2>/dev/null)"; }
hdr_has() { tr -d '\r' <"$HDR" | grep -qi "^$1:"; }
NOJSON='{}'
MCP_INIT='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}'
mcp() { req -H "$1" -X POST -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' --data "$MCP_INIT" "$B/mcp"; }
get()  { req -H "$1" "$B/act/$2"; }                                       # HEADER PATH
post() { req -H "$1" -X POST -H "$JA" -d "${3:-$NOJSON}" "$B/act/$2"; }  # HEADER PATH [JSON]
put()  { req -H "$1" -X PUT -H "$JA" -d "$3" "$B/act/$2"; }               # HEADER PATH JSON
gets()  { local w="$1"; shift; get "$@"; [ "$ST" = "$w" ]; }              # STATUS, then as get
posts() { local w="$1"; shift; post "$@"; [ "$ST" = "$w" ]; }
puts()  { local w="$1"; shift; put "$@"; [ "$ST" = "$w" ]; }
says()  { local w="$1"; shift; post "$@"; [ "$ST" = 200 ] && [ "$BODY" = "$w" ]; }   # BODY, then as post
signed_in()  { gets 200 "$1" schedules; }     # HEADER. This route costs no quota.
signed_out() { gets 401 "$1" schedules; }
# The answer of an invalid credential on one path, kept to compare a refusal with byte by byte.
as_invalid() { [ "$ST" = 401 ] && [ "$BODY" = "$1" ] && hdr_has www-authenticate; }
get_invalid()  { get "$2" "$3"; as_invalid "$1"; }
put_invalid()  { put "$2" "$3" '{"seed":"2"}'; as_invalid "$1"; }
mcp_invalid()  { mcp "$2"; as_invalid "$1"; }
mcp_ok()       { mcp "$1"; [ "$ST" = 200 ]; }
problem_is() { [ "$ST" = "$1" ] && [ "$(printf '%s' "$BODY" | jq -r .restact_code 2>/dev/null)" = "$2" ]; }
# The refusal of a verb that runs as a refused owner: the whole sentence, nothing that says when to retry.
owner_refused() { problem_is 503 unavailable && [ "$(printf '%s' "$BODY" | jq -r .detail)" = "$D5" ] && ! hdr_has retry-after; }
post_owner_refused() { post "$@"; owner_refused; }
get_owner_refused()  { get "$@"; owner_refused; }

OPEN='"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}'
# A folder whose hook fires for what others create below it: a hook fires only for what its owner may read.
FOLDER='"$policy":{"read":["public"],"write":["owner"],"delete":["owner"],"inherit":["read"]}'
mkobj() { # HEADER PATH [POLICY-MEMBER]: an object everybody reads, so a cell can look while its owner is refused
  put "$1" "$2" "{\"seed\":\"1\",${3:-$OPEN}}"; case "$ST" in 2??) ;; *) bad "setup: PUT $2 -> $ST ${BODY:0:200}";; esac
}
dep() { # HEADER ROUTE QUERY SRC
  local ex='&exec=public'; case "$3" in *exec=*) ex= ;; esac
  req -H "$1" -X POST -H "$JS" --data-binary "$4" "$B/act/modules?verb=$2&lang=text/javascript&$WALL&$3$ex"
  [ "$ST" = 201 ] || bad "setup: deploy $2 ($3) -> $ST ${BODY:0:200}"
}
prop() { curl -gs --max-time "$MAXT" "$B/act/$1" | jq -r --arg k "$2" '.[$k] // ""' 2>/dev/null; }    # PATH NAME, as anonymous
prop_is() { [ "$(prop "$1" "$2")" = "$3" ]; }
above() { [ "$(prop "$1" n)" -gt "$2" ] 2>/dev/null; }                    # PATH N: the counter passed N
say_src()   { printf 'function invoke(i){ return "%s"; }' "$1"; }
pass_src()  { printf 'function invoke(i){ return compose("%s",""); }' "$1"; }
count_src() { printf 'function invoke(i){ var n=Number(obj.getAt("%s","n")||"0")+1; obj.setAt("%s","n",String(n)); return "ran"; }' "$1" "$1"; }
wait_src()  { printf 'for(;;){ if(String(obj.getAt("%s","go"))==="1") break; }' "$1"; }
gate()      { put "$1" "$2" "{\"go\":\"$3\"}"; case "$ST" in 2??) ;; *) bad "setup: gate $2 -> $ST";; esac; }   # HEADER PATH 0|1

# ---- 1. sign-in ----------------------------------------------------------------------------------------------------
# sign_in_case LABEL NAME GOOD-HEADER INVALID-HEADER PATH MCP-STATUS: PATH is readable by everybody, so a step down to
# anonymous would answer 200 there.
sign_in_case() {
  local l="$1" name="$2" good="$3" inv="$4" path="$5" ref mref
  ctl "$l: reads $path" gets 200 "$good" "$path"
  ctl "$l: /mcp" mcp_ok "$good"
  get "$inv" "$path"; ref="$BODY"; ctl "$l: an invalid credential is 401 on an object everybody reads" as_invalid "$ref"
  mcp "$inv"; mref="$BODY"; ctl "$l: and on /mcp" as_invalid "$mref"
  refuse "$name" gets 401 "$good" "$path"
  during "$l: a read is answered as an invalid credential" get_invalid "$ref" "$good" "$path"
  during "$l: a write is answered as an invalid credential" put_invalid "$ref" "$good" "$path"
  during "$l: /mcp is answered as an invalid credential" mcp_invalid "$mref" "$good"
  during "$l: anonymous still reads the object" gets 200 'X-None: 1' "$path"
}
sign_in_back() { # LABEL NAME GOOD-HEADER PATH
  allow "$2" gets 200 "$3" "$4"
  back "$1: the same credential reads again" gets 200 "$3" "$4"
  back "$1: /mcp" mcp_ok "$3"
}
c1_sign_in() {
  local p="$1" ch oh ih sh st n
  say "[$p] 1 sign-in"
  ch="$(bearer "$(mint "$p-carol")")"; mkobj "$ch" "$p-open"
  n="$p-hs"; oh="$(bearer "$(mint "$n")")"; ih="$(bearer "$(mint "$p-HS")")"
  ctl "a name that differs in case signs in" signed_in "$ih"
  sign_in_case "[$p] HS256" "$n" "$oh" "$(bearer "$(mint "$n" "$WRONG")")" "$p-open"
  during "[$p] a name that differs in case is somebody else" signed_in "$ih"
  sign_in_back "[$p] HS256" "$n" "$oh" "$p-open"

  n="$p-oidc"; oh="$(bearer "$(mint_oidc "$n" "$RUN_DIR/oidc.key")")"
  sign_in_case "[$p] OIDC" "$n" "$oh" "$(bearer "$(mint_oidc "$n" "$RUN_DIR/oidc-other.key")")" "$p-open"
  sign_in_back "[$p] OIDC" "$n" "$oh" "$p-open"

  n="$p-hdr"
  sign_in_case "[$p] trusted header" "$n" "X-Test-User: $n" 'X-Test-User: anonymous' "$p-open"
  during "[$p] trusted header: a valid bearer beside it does not take over" both_refused "X-Test-User: $n" "$ch" "$p-open"
  sign_in_back "[$p] trusted header" "$n" "X-Test-User: $n" "$p-open"

  # A sub-token passes authentication on /mcp and is refused per tool, so initialize answers it.
  n="$p-sub"; sh="$(bearer "$(mint "$n")")"
  post "$sh" tokens/sub "{\"prefix\":\"$p-open\",\"ttl_seconds\":900}"; st="$(printf '%s' "$BODY" | jq -r '.token // ""')"
  [ -n "$st" ] || bad "setup: no sub-token: $ST ${BODY:0:200}"
  sign_in_case "[$p] sub-token" "$n" "$(bearer "$st")" "$(bearer "${st%.*}.$(printf 'A%.0s' $(seq 1 43))")" "$p-open"
  sign_in_back "[$p] sub-token" "$n" "$(bearer "$st")" "$p-open"
}
both_refused() { req -H "$1" -H "$2" "$B/act/$3"; [ "$ST" = 401 ]; }

# ---- 2. delegated tokens -------------------------------------------------------------------------------------------
GRANT_T=urn:restact:params:oauth:token-type:grant
ACCESS_T=urn:ietf:params:oauth:token-type:access_token
SECRET_T=urn:restact:params:oauth:token-type:grant-secret
grant() { # SUBJECT-HEADER ACTOR -> GID, a grant that may write
  post "$1" tokens/grants "{\"actor\":\"$2\"}"; GID="$(printf '%s' "$BODY" | jq -r '.id // ""')"
  req -H "$1" -X PATCH -H "$JA" --data '{"read_only":false}' "$B/act/tokens/grants/$GID"
  [ "$ST" = 200 ] || bad "setup: grant to $2 -> $ST ${BODY:0:200}"
}
client_grant() { # SUBJECT-HEADER -> GID CLIENT CODE VERIFIER
  local ch; VERIFIER="$(openssl rand -hex 32)"; ch="$(printf '%s' "$VERIFIER" | openssl dgst -sha256 -binary | b64url)"
  post "$1" tokens/grants "{\"client\":{\"label\":\"t\",\"code_challenge\":\"$ch\",\"code_challenge_method\":\"S256\"}}"
  GID="$(printf '%s' "$BODY" | jq -r '.id // ""')"; CLIENT="$(printf '%s' "$BODY" | jq -r '.actor.id // ""')"; CODE="$(printf '%s' "$BODY" | jq -r '.code // ""')"
  [ -n "$CODE" ] || bad "setup: client grant -> $ST"
}
redeem() { post 'X-None: 1' tokens/grants/redeem "{\"code\":\"$1\",\"code_verifier\":\"$2\"}"; GSECRET="$(printf '%s' "$BODY" | jq -r '.grant_secret // ""' 2>/dev/null)"; }
exchange() { # GID ACTOR-TOKEN [ACTOR-TYPE] -> DT, and GSECRET when the actor is a client
  req -X POST -H "$FORM" --data-urlencode 'grant_type=urn:ietf:params:oauth:grant-type:token-exchange' \
    --data-urlencode "subject_token=$1" --data-urlencode "subject_token_type=$GRANT_T" \
    --data-urlencode "actor_token=$2" --data-urlencode "actor_token_type=${3:-$ACCESS_T}" "$B/act/tokens/exchange"
  DT="$(printf '%s' "$BODY" | jq -r '.access_token // ""' 2>/dev/null)"
  [ "${3:-}" != "$SECRET_T" ] || GSECRET="$(printf '%s' "$BODY" | jq -r '.grant_secret // ""' 2>/dev/null)"
}
invalid_grant() { [ "$ST" = 401 ] && [ "$(printf '%s' "$BODY" | jq -r .error 2>/dev/null)" = invalid_grant ]; }
exchange_refused() { exchange "$@"; invalid_grant; }
exchange_ok() { exchange "$@"; [ "$ST" = 200 ] && [ -n "$DT" ]; }
redeem_refused() { redeem "$@"; invalid_grant; }
redeem_ok() { redeem "$@"; [ "$ST" = 200 ] && [ -n "$GSECRET" ]; }
bound_actor() { # HEADER PATH BODY: a mint the actor of a live grant may not make
  post "$@"; problem_is 403 delegation-bound
}
lists_grant() { get "$1" tokens/grants; [ "$ST" = 200 ] && case "$BODY" in *"\"$2\""*) return 0;; esac; return 1; }

c2_delegation() {
  local p="$1" ch sh bt bh gid dt ref cc cv dh et eh g2 dt2 sec cid id2
  say "[$p] 2 delegated tokens: the grant's subject is refused"
  ch="$(bearer "$(mint "$p-carol")")"; mkobj "$ch" "$p-dopen"
  sh="$(bearer "$(mint "$p-gsam")")"; bt="$(mint "$p-gbob")"; bh="$(bearer "$bt")"
  grant "$sh" "$p-gbob"; exchange "$GID" "$bt"; dt="$DT"
  req -H "$sh" -X DELETE "$B/act/tokens/grants/$GID"
  get "$(bearer "$dt")" "$p-dopen"; ref="$BODY"; ctl "[$p] the token of a revoked grant is 401" as_invalid "$ref"
  ctl "[$p] a revoked grant's exchange is invalid_grant" exchange_refused "$GID" "$bt"
  grant "$sh" "$p-gbob"; gid="$GID"
  ctl "[$p] the exchange" exchange_ok "$gid" "$bt"; dt="$DT"
  ctl "[$p] the delegated token reads" gets 200 "$(bearer "$dt")" "$p-dopen"
  client_grant "$sh"; ctl "[$p] a client's code redeems" redeem_ok "$CODE" "$VERIFIER"
  client_grant "$sh"; cc="$CODE"; cv="$VERIFIER"
  ctl "[$p] the actor of the live grant may not create a grant" bound_actor "$bh" tokens/grants "{\"actor\":\"$p-x\"}"
  ctl "[$p] nor a sub-token" bound_actor "$bh" tokens/sub "{\"prefix\":\"$p-dopen\"}"
  refuse "$p-gsam" signed_out "$sh"
  during "[$p] the delegated token is answered as a revoked one" get_invalid "$ref" "$(bearer "$dt")" "$p-dopen"
  during "[$p] and is 401 on /mcp" mcp_invalid "$ref" "$(bearer "$dt")"
  during "[$p] an exchange is invalid_grant" exchange_refused "$gid" "$bt"
  during "[$p] a redemption is invalid_grant" redeem_refused "$cc" "$cv"
  during "[$p] the actor itself signs in" signed_in "$bh"
  during "[$p] the actor still may not create a grant" bound_actor "$bh" tokens/grants "{\"actor\":\"$p-x\"}"
  during "[$p] nor a sub-token" bound_actor "$bh" tokens/sub "{\"prefix\":\"$p-dopen\"}"
  allow "$p-gsam" signed_in "$sh"
  back "[$p] the delegated token reads" gets 200 "$(bearer "$dt")" "$p-dopen"
  back "[$p] the grant exchanges" exchange_ok "$gid" "$bt"
  req -H "$sh" -X DELETE "$B/act/tokens/grants/$gid"
  ctl "[$p] once revoked, the actor mints a sub-token" posts 200 "$bh" tokens/sub "{\"prefix\":\"$p-dopen\"}"

  say "[$p] 2 delegated tokens: the grant's actor is refused"
  dh="$(bearer "$(mint "$p-gdan")")"; et="$(mint "$p-geve")"; eh="$(bearer "$et")"
  grant "$dh" "$p-geve"; gid="$GID"; exchange "$gid" "$et"; dt="$DT"
  grant "$dh" "$p-geve"; g2="$GID"; exchange "$g2" "$et"; dt2="$DT"
  ctl "[$p] the agent's token reads" gets 200 "$(bearer "$dt")" "$p-dopen"
  refuse "$p-geve" signed_out "$eh"
  during "[$p] the agent's token is answered as a revoked one" get_invalid "$ref" "$(bearer "$dt")" "$p-dopen"
  during "[$p] an exchange is invalid_grant" exchange_refused "$gid" "$et"
  during "[$p] the grant's subject signs in" signed_in "$dh"
  during "[$p] and lists the grant" lists_grant "$dh" "$gid"
  during "[$p] and revokes it" revokes "$dh" "$gid"
  allow "$p-geve" signed_in "$eh"
  back "[$p] the other grant's token reads" gets 200 "$(bearer "$dt2")" "$p-dopen"
  back "[$p] the revoked one stays revoked" get_invalid "$ref" "$(bearer "$dt")" "$p-dopen"

  # A client actor has no sign-in of its own, so its exchange and its redemption show the grant's own check.
  say "[$p] 2 delegated tokens: a client actor is refused"
  client_grant "$dh"; gid="$GID"; cid="$CLIENT"
  ctl "[$p] the client redeems" redeem_ok "$CODE" "$VERIFIER"; sec="$GSECRET"
  ctl "[$p] and exchanges" exchange_ok "$gid" "$sec" "$SECRET_T"; sec="$GSECRET"; dt="$DT"
  client_grant "$dh"; id2="$CLIENT"; cc="$CODE"; cv="$VERIFIER"
  subject refuse "$id2" || bad "restactd subject refuse of a second client -> not 0"
  refuse "$cid" gets 401 "$(bearer "$dt")" "$p-dopen"
  during "[$p] the client's exchange is invalid_grant" exchange_refused "$gid" "$sec" "$SECRET_T"
  during "[$p] the second client's redemption is invalid_grant" redeem_refused "$cc" "$cv"
  allow "$cid" gets 200 "$(bearer "$dt")" "$p-dopen"
  back "[$p] the refused exchange used nothing up: the same secret works" exchange_ok "$gid" "$sec" "$SECRET_T"
  subject allow "$id2" || bad "restactd subject allow of the second client -> not 0"
}
revokes() { req -H "$1" -X DELETE "$B/act/tokens/grants/$2"; [ "$ST" = 204 ]; }

# ---- 3. schedules and subscriptions ----------------------------------------------------------------------------------
register() { # HEADER schedules|subscriptions JSON -> RID
  post "$@"; RID="$(printf '%s' "$BODY" | jq -r '.id // ""')"; [ -n "$RID" ] || bad "setup: $2 -> $ST ${BODY:0:200}"
}
field() { get "$1" "$2"; printf '%s' "$BODY" | jq -r "$3" 2>/dev/null; }  # HEADER PATH FILTER
field_is() { get "$1" "$2"; [ "$ST" = 200 ] && [ "$(printf '%s' "$BODY" | jq -r "$3" 2>/dev/null)" = "$4" ]; }
between() { [ -n "$1" ] && [ "$1" -ge "$2" ] 2>/dev/null && [ "$1" -le "$3" ]; }
publish_to() { local n; n="$(openssl rand -hex 8)"; put "$1" "$2" "{\"v\":\"$n\"}"; case "$ST" in 2??) ;; *) bad "setup: publish on $2 -> $ST ${BODY:0:160}";; esac; }

c3_registrations() {
  local p="$1" ch sh sid uid n0 m0 w0 t0 t1 n1 i
  say "[$p] 3 schedule and subscription"
  ch="$(bearer "$(mint "$p-carol")")"; sh="$(bearer "$(mint "$p-ssam")")"
  mkobj "$sh" "$p-tick"; mkobj "$sh" "$p-recv"; mkobj "$ch" "$p-wit"; mkobj "$ch" "$p-topic"
  dep "$sh" "$p-tick:run" 'kind=action&exec=owner' "$(count_src "$p-tick")"
  dep "$sh" "$p-recv:run" 'kind=action&exec=owner' "$(count_src "$p-recv")"
  dep "$ch" "$p-wit:run" 'kind=action&exec=owner' "$(count_src "$p-wit")"
  register "$sh" schedules "{\"target\":\"$p-tick:run\",\"intervalSeconds\":1}"; sid="$RID"
  register "$sh" subscriptions "{\"topic\":\"$p-topic\",\"target\":\"$p-recv:run\"}"; uid="$RID"
  register "$ch" subscriptions "{\"topic\":\"$p-topic\",\"target\":\"$p-wit:run\"}"
  ctl "[$p] the schedule fires" field_is "$sh" "schedules/$sid" .lastOutcome ok
  publish_to "$ch" "$p-topic"
  ctl "[$p] the subscription fires" prop_is "$p-recv" n 1
  ctl "[$p] and somebody else's on the same topic" prop_is "$p-wit" n 1
  refuse "$p-ssam" signed_out "$sh"; t0="$(date +%s)"  # wallclock-ok: compared with lastError.at, a time the host stored
  # A firing that had begun may still end; from here on nothing may.
  sleep 1; n0="$(prop "$p-tick" n)"; m0="$(prop "$p-recv" n)"; w0="$(prop "$p-wit" n)"
  for i in 1 2 3; do publish_to "$ch" "$p-topic"; ctl "[$p] somebody else's subscription fires for event $i" prop_is "$p-wit" n $((w0 + i)); done
  [ "$IN" = 0 ] || sleep 3   # a quiet window: three more firings are due in it
  during "[$p] the schedule did not run its target" prop_is "$p-tick" n "$n0"
  during "[$p] the subscription did not run its target" prop_is "$p-recv" n "$m0"
  t1="$(mono_s)"
  allow "$p-ssam" signed_in "$sh"
  back "[$p] the subscription is still there and holds the refused firings as errors" field_is "$sh" "subscriptions/$uid" '"\(.lastOutcome) \(.consecutiveFailures)"' "error 3"
  back "[$p] with the code unavailable" field_is "$sh" "subscriptions/$uid" .lastError.code unavailable
  back "[$p] the schedule's last error has the code unavailable" field_is "$sh" "schedules/$sid" .lastError.code unavailable
  # wallclock-ok: compared with lastError.at, a time the host stored
  back "[$p] from the time of the refusal" between "$(field "$sh" "schedules/$sid" .lastError.at)" "$t0" "$(date +%s)"
  back "[$p] the schedule fires again" above "$p-tick" "$n0"
  back "[$p] and its outcome is ok" field_is "$sh" "schedules/$sid" .lastOutcome ok
  n1="$(prop "$p-tick" n)"
  back "[$p] the schedule's missed firings are not made up" test "${n1:-0}" -le $(( ${n0:-0} + $(mono_s) - t1 + 1 ))
  back "[$p] nor the subscription's" prop_is "$p-recv" n "$m0"
  publish_to "$ch" "$p-topic"
  back "[$p] the next event fires it once" prop_is "$p-recv" n $((m0 + 1))
  back "[$p] and its outcome is ok" field_is "$sh" "subscriptions/$uid" .lastOutcome ok
  req -H "$sh" -X DELETE "$B/act/schedules/$sid"
}

# The cap is on calls, so twice the cap in deliveries shows whether they are charged. Each publisher stays under it.
c3_quota() {
  local p="$1" ch sh th i k ph pol uid tid; shift
  say "[$p] 3 a refused firing costs no quota"
  start_host "$@" RESTACT_QUOTA_CALLS=20 || return
  ch="$(bearer "$(mint "$p-qcarol")")"; sh="$(bearer "$(mint "$p-qsam")")"; th="$(bearer "$(mint "$p-qtim")")"
  pol='"$policy":{"read":["public"],"write":["owner"'; for i in 1 2 3 4 5 6; do pol="$pol,\"sub:$p-pub$i\""; done; pol="$pol],\"delete\":[\"owner\"]}"
  mkobj "$ch" "$p-qs" "$pol"; mkobj "$ch" "$p-qt" "$pol"
  mkobj "$sh" "$p-qsj"; mkobj "$th" "$p-qtj"
  dep "$sh" "$p-qsj:run" 'kind=action&exec=owner' "$(say_src ran)"; dep "$th" "$p-qtj:run" 'kind=action&exec=owner' "$(say_src ran)"
  register "$sh" subscriptions "{\"topic\":\"$p-qs\",\"target\":\"$p-qsj:run\"}"; uid="$RID"
  register "$th" subscriptions "{\"topic\":\"$p-qt\",\"target\":\"$p-qtj:run\"}"; tid="$RID"
  publish_to "$ch" "$p-qs"
  ctl "[$p] the subscription fires under the cap" field_is "$sh" "subscriptions/$uid" .lastOutcome ok
  for i in 1 2 3 4; do ph="$(bearer "$(mint "$p-pub$i")")"; for k in 1 2 3 4 5 6; do publish_to "$ph" "$p-qt"; done; done
  ctl "[$p] 24 deliveries use up the cap of 20" field_is "$th" "subscriptions/$tid" '"\(.lastOutcome) \(.lastError.code)"' "skipped quota"
  refuse "$p-qsam" signed_out "$sh"
  for i in 1 2 3 4; do ph="$(bearer "$(mint "$p-pub$i")")"; for k in 1 2 3 4 5 6; do publish_to "$ph" "$p-qs"; done; done
  [ "$IN" = 0 ] || sleep 3   # the owner cannot read its record while refused, so nothing shows that the last delivery was judged
  allow "$p-qsam" signed_in "$sh"
  back "[$p] 24 refused deliveries were errors" field_is "$sh" "subscriptions/$uid" '"\(.lastOutcome) \(.lastError.code)"' "error unavailable"
  ph="$(bearer "$(mint "$p-pub5")")"; publish_to "$ph" "$p-qs"
  back "[$p] and none was charged: the next one runs" field_is "$sh" "subscriptions/$uid" .lastOutcome ok
}

# ---- 4. hooks --------------------------------------------------------------------------------------------------------
writes_child() { puts 201 "$1" "$2" '{"v":"1"}'; }
log_since() { tail -c +"$(($1 + 1))" "$LOG" | grep -aqi "$2"; }
c4_hooks() {
  local p="$1" ch sh bh at
  say "[$p] 4 lifecycle hook"
  sh="$(bearer "$(mint "$p-hsam")")"; bh="$(bearer "$(mint "$p-hbob")")"; ch="$(bearer "$(mint "$p-carol")")"
  mkobj "$sh" "$p-hk" "$FOLDER"; mkobj "$sh" "$p-hm"; mkobj "$ch" "$p-hw"
  dep "$sh" "$p-hk/{id}:onCreate" kind=action "$(count_src "$p-hm")"
  dep "$ch" "$p-hw:run" kind=action "function invoke(i){ obj.setAt(\"$p-hk/\"+JSON.parse(i).k,\"v\",\"1\"); return \"wrote\"; }"
  ctl "[$p] bob creates an object below the hook" writes_child "$bh" "$p-hk/1"
  ctl "[$p] the hook fired" prop_is "$p-hm" n 1
  ctl "[$p] a verb's write" says wrote "$bh" "$p-hw:run" '{"k":"v1"}'
  ctl "[$p] fires it too" prop_is "$p-hm" n 2
  refuse "$p-hsam" signed_out "$sh"; at="$(file_size "$LOG")"
  during "[$p] bob's write succeeds" writes_child "$bh" "$p-hk/2"
  during "[$p] and the log has a line on the hook" log_since "$at" hook
  during "[$p] a verb's write succeeds" says wrote "$bh" "$p-hw:run" '{"k":"v2"}'
  during "[$p] the hook fired for neither" prop_is "$p-hm" n 2
  during "[$p] the object is stored" prop_is "$p-hk/2" v 1
  allow "$p-hsam" signed_in "$sh"
  back "[$p] bob creates another" writes_child "$bh" "$p-hk/3"
  back "[$p] the hook fires, once" prop_is "$p-hm" n 3
}

# ---- 5. runs_as=owner verbs --------------------------------------------------------------------------------------------
deliver() { # ROUTE BODYFILE
  req -X POST -H "$JA" -H 'X-GitHub-Event: push' -H "X-Hub-Signature-256: sha256=$(openssl dgst -sha256 -hmac "$HOOKKEY" "$2" | sed 's/^.*= //')" --data-binary @"$2" "$B/act/$1"
}
delivered() { deliver "$1" "$2"; [ "$ST" = 200 ] && [ "$BODY" = "$3" ] && ! hdr_has restact-webhook-replay; }
deliver_refused() { deliver "$@"; owner_refused; }
replayed() { deliver "$@"; [ "$ST" = 200 ] && hdr_has restact-webhook-replay; }
same_refusal() { post "$2" "$3"; [ "$ST $BODY" = "$1" ]; }                 # the answer kept from before the refusal

c5_owner_run() {
  local p="$1" ch sh bh n r403 r401 d="$RUN_DIR/delivery-$1"
  say "[$p] 5 runs_as=owner verbs"
  sh="$(bearer "$(mint "$p-osam")")"; bh="$(bearer "$(mint "$p-obob")")"; ch="$(bearer "$(mint "$p-carol")")"
  mkobj "$sh" "$p-ow"; mkobj "$sh" "$p-oc"; mkobj "$sh" "$p-oa/1"; mkobj "$bh" "$p-op"; mkobj "$sh" "$p-oh"
  dep "$sh" "$p-ow:run" 'kind=action&runs_as=owner' "$(count_src "$p-ow")"
  dep "$sh" "$p-ow:look" 'kind=function&runs_as=owner' "$(say_src looked)"
  dep "$sh" "$p-oc:run" 'kind=action&runs_as=owner&exec=owner' "$(count_src "$p-oc")"
  dep "$sh" "$p-oa/{id}:get" 'kind=function&runs_as=owner' "$(say_src got)"
  dep "$bh" "$p-op:run" "kind=action&calls=$p-ow:run" "$(pass_src "$p-ow:run")"
  put "$sh" "ws/$p/secrets/hook" "{\"verifiers\":\"[{\\\"route\\\":\\\"$p-oh:recv\\\",\\\"owner\\\":\\\"$p-osam\\\"}]\"}"
  post "$sh" "ws/$p/secrets/hook:seal" "{\"value\":\"$HOOKKEY\"}"; [ "$ST" = 200 ] || bad "setup: seal -> $ST ${BODY:0:200}"
  dep "$sh" "$p-oh:recv" "kind=action&http=true&runs_as=owner&verify=github&verify_secret=ws/$p/secrets/hook&request_headers=x-github-event" \
    'function handle(i){ var n = Number(obj.get("n") || "0") + 1; obj.set("n", String(n)); return {status: 200, body: "ran:" + n}; }'
  printf '{"d":1,"run":"%s"}' "$$" >"$d.1"; printf '{"d":2,"run":"%s"}' "$$" >"$d.2"
  ctl "[$p] bob calls it" says ran "$bh" "$p-ow:run"
  ctl "[$p] anonymous calls it" says ran 'X-None: 1' "$p-ow:run"
  ctl "[$p] a function" gets 200 "$bh" "$p-ow:look"
  ctl "[$p] composed" says ran "$bh" "$p-op:run"
  ctl "[$p] an accessor" gets 200 "$bh" "$p-oa/1"
  ctl "[$p] whose code answered" test "$BODY" = got
  ctl "[$p] a signed delivery" delivered "$p-oh:recv" "$d.1" ran:1
  ctl "[$p] bob may not call the owner's own verb" posts 403 "$bh" "$p-oc:run"; r403="$ST $BODY"
  ctl "[$p] nor may anonymous" posts 401 'X-None: 1' "$p-oc:run"; r401="$ST $BODY"
  n="$(prop "$p-ow" n)"
  refuse "$p-osam" signed_out "$sh"
  during "[$p] bob's call is 503 unavailable, the fixed sentence, no Retry-After" post_owner_refused "$bh" "$p-ow:run"
  during "[$p] anonymous gets the same" post_owner_refused 'X-None: 1' "$p-ow:run"
  during "[$p] a function gets the same" get_owner_refused "$bh" "$p-ow:look"
  during "[$p] composed gets the same" post_owner_refused "$bh" "$p-op:run"
  during "[$p] an accessor gets the same" get_owner_refused "$bh" "$p-oa/1"
  during "[$p] a delivery gets the same" deliver_refused "$p-oh:recv" "$d.2"
  during "[$p] and again, not 409 and not a replay" deliver_refused "$p-oh:recv" "$d.2"
  during "[$p] a caller without execute gets the answer it got before" same_refusal "$r403" "$bh" "$p-oc:run"
  during "[$p] and so does anonymous" same_refusal "$r401" 'X-None: 1' "$p-oc:run"
  during "[$p] none of these ran" prop_is "$p-ow" n "$n"
  allow "$p-osam" signed_in "$sh"
  back "[$p] bob calls it" says ran "$bh" "$p-ow:run"
  back "[$p] anonymous calls it" says ran 'X-None: 1' "$p-ow:run"
  back "[$p] composed" says ran "$bh" "$p-op:run"
  back "[$p] the accessor" gets 200 "$bh" "$p-oa/1"
  back "[$p] the refused delivery held no claim: sent again, it runs" delivered "$p-oh:recv" "$d.2" ran:2
  back "[$p] and only then is it a replay" replayed "$p-oh:recv" "$d.2"
}

# ---- 6. work installed under a grant -----------------------------------------------------------------------------------
delegation_bound() { post "$@"; problem_is 403 delegation-bound; }
# Both rows of ADR-0225 D5 name this case: the grant's subject owns the verb. Either refusal is right, running is not.
either_refused() { post "$@"; problem_is 403 delegation-bound || owner_refused; }
c6_installed() {
  local p="$1" dh et eh bh ah sid n k h
  say "[$p] 6 work an agent installed"
  dh="$(bearer "$(mint "$p-idan")")"; et="$(mint "$p-ieve")"; eh="$(bearer "$et")"; bh="$(bearer "$(mint "$p-ibob")")"
  mkobj "$dh" "$p-iv"; mkobj "$dh" "$p-is"; mkobj "$dh" "$p-ih" "$FOLDER"; mkobj "$dh" "$p-im"
  dep "$dh" "$p-is:run" 'kind=action&exec=owner' "$(count_src "$p-is")"
  grant "$dh" "$p-ieve"; ctl "[$p] the agent's exchange" exchange_ok "$GID" "$et"; ah="$(bearer "$DT")"
  dep "$ah" "$p-iv:run" 'kind=action&runs_as=owner' "$(count_src "$p-iv")"
  dep "$ah" "$p-ih/{id}:onCreate" kind=action "$(count_src "$p-im")"
  register "$ah" schedules "{\"target\":\"$p-is:run\",\"intervalSeconds\":1}"; sid="$RID"
  ctl "[$p] the agent's verb runs for bob" says ran "$bh" "$p-iv:run"
  ctl "[$p] its schedule fires" field_is "$dh" "schedules/$sid" .lastOutcome ok
  ctl "[$p] its hook: bob creates an object" writes_child "$bh" "$p-ih/1"
  ctl "[$p] and it fired" prop_is "$p-im" n 1
  refuse "$p-ieve" signed_out "$eh"
  during "[$p] actor refused: the verb is delegation-bound" delegation_bound "$bh" "$p-iv:run"
  during "[$p] actor refused: the schedule is delegation-bound" field_is "$dh" "schedules/$sid" '"\(.lastOutcome) \(.lastError.code)"' "skipped delegation-bound"
  k="$(prop "$p-is" n)"; during "[$p] actor refused: bob's write succeeds" writes_child "$bh" "$p-ih/2"
  during "[$p] actor refused: the hook did not fire" prop_is "$p-im" n 1
  [ "$IN" = 0 ] || sleep 2   # a quiet window: two firings are due in it
  during "[$p] actor refused: the schedule's target did not run" prop_is "$p-is" n "$k"
  during "[$p] actor refused: the verb ran once in all" prop_is "$p-iv" n 1
  allow "$p-ieve" signed_in "$eh"
  back "[$p] the agent's verb runs" says ran "$bh" "$p-iv:run"
  back "[$p] its schedule fires" above "$p-is" "$k"
  back "[$p] its hook: bob creates an object" writes_child "$bh" "$p-ih/3"
  back "[$p] and it fires" prop_is "$p-im" n 2
  n="$(prop "$p-iv" n)"; h="$(prop "$p-im" n)"
  refuse "$p-idan" signed_out "$dh"
  during "[$p] subject refused: the verb is refused" either_refused "$bh" "$p-iv:run"
  during "[$p] subject refused: it did not run" prop_is "$p-iv" n "$n"
  during "[$p] subject refused: bob's write succeeds" writes_child "$bh" "$p-ih/4"
  during "[$p] subject refused: the hook did not fire" prop_is "$p-im" n "$h"
  allow "$p-idan" signed_in "$dh"
  back "[$p] the agent's verb runs once more" says ran "$bh" "$p-iv:run"
  req -H "$dh" -X DELETE "$B/act/schedules/$sid"
}

# ---- 7. open streams ----------------------------------------------------------------------------------------------------
listen_to() { # HEADER TOPIC FILE -> LPID
  : >"$3"; curl -gsN --max-time 90 -H "$1" -H 'Accept: text/event-stream' "$B/act/$2" >"$3" 2>/dev/null &
  LPID=$!; BG+=("$LPID")
}
heard() { grep -ac '^event: onChange' "$1"; }                            # an event names its object, not what was written
over() { ! test_host_running "$1"; }
# A stream may open after the event was sent, so the event is repeated until it arrives.
heard_past() { publish_to "$1" "$2"; sleep 0.2; [ "$(heard "$3")" -gt "$4" ]; }   # HEADER TOPIC FILE N
c7_streams() {
  local p="$1" ch sh bh f="$RUN_DIR/sse-$1" sp bp ref n
  say "[$p] 7 open event streams"
  ch="$(bearer "$(mint "$p-carol")")"; sh="$(bearer "$(mint "$p-esam")")"; bh="$(bearer "$(mint "$p-ebob")")"
  mkobj "$ch" "$p-news"
  get "$(bearer "$(mint "$p-esam" "$WRONG")")" "$p-news"; ref="$BODY"
  listen_to "$sh" "$p-news" "$f.sam"; sp=$LPID; listen_to "$bh" "$p-news" "$f.bob"; bp=$LPID
  ctl "[$p] sam's stream carries an event" heard_past "$ch" "$p-news" "$f.sam" 0
  ctl "[$p] and bob's" heard_past "$ch" "$p-news" "$f.bob" 0
  ctl "[$p] sam's stream is open" test_host_running "$sp"
  refuse "$p-esam" signed_out "$sh"
  during "[$p] sam's stream ends" over "$sp"; n="$(heard "$f.sam")"
  during "[$p] bob's is open" test_host_running "$bp"
  during "[$p] and carries the next event" heard_past "$ch" "$p-news" "$f.bob" "$(heard "$f.bob")"
  during "[$p] sam's got nothing more" test "$(heard "$f.sam")" = "$n"
  during "[$p] a reconnect is answered as an invalid credential" stream_invalid "$ref" "$sh" "$p-news"
  allow "$p-esam" signed_in "$sh"
  listen_to "$sh" "$p-news" "$f.again"
  back "[$p] a new stream carries events" heard_past "$ch" "$p-news" "$f.again" 0
  kill "$bp" "$LPID" "$sp" 2>/dev/null
}
stream_invalid() { req --max-time 5 -H "$2" -H 'Accept: text/event-stream' "$B/act/$3"; as_invalid "$1"; }

# ---- 8. what is already running -------------------------------------------------------------------------------------------
call_bg() { # HEADER ROUTE FILE -> CPID: the call's status and body
  : >"$3"; curl -gs --max-time 60 -w '\n%{http_code}' -H "$1" -X POST -H "$JA" -d '{}' "$B/act/$2" >"$3" 2>/dev/null &
  CPID=$!; BG+=("$CPID")
}
answered() { [ "$(tr '\n' ' ' <"$1")" = "$2" ]; }                          # FILE "BODY STATUS"
c8_running() {
  local p="$1" ch sh bh f="$RUN_DIR/bg-$1" op tree late
  say "[$p] 8 what is already running"
  ch="$(bearer "$(mint "$p-carol")")"; sh="$(bearer "$(mint "$p-rsam")")"; bh="$(bearer "$(mint "$p-rbob")")"
  mkobj "$ch" "$p-g1"; mkobj "$ch" "$p-g2"; mkobj "$sh" "$p-ra"; mkobj "$sh" "$p-rc"; mkobj "$sh" "$p-rt"; mkobj "$sh" "$p-rh"; mkobj "$sh" "$p-rm"; mkobj "$bh" "$p-rl"
  dep "$sh" "$p-ra:run" "kind=action&$SPIN" "function invoke(i){ $(wait_src "$p-g1") obj.setAt(\"$p-ra\",\"n\",\"1\"); return \"done\"; }"
  dep "$sh" "$p-rc:run" 'kind=action&runs_as=owner' "$(say_src child)"
  dep "$sh" "$p-rh/{id}:onCreate" kind=action "$(count_src "$p-rm")"
  dep "$sh" "$p-rt:run" "kind=action&runs_as=owner&$SPIN&calls=$p-rc:run" \
    "function invoke(i){ $(wait_src "$p-g1") var a=compose(\"$p-rc:run\",\"\"); obj.setAt(\"$p-rh/\"+Date.now(),\"v\",\"1\"); return a+\"+\"+compose(\"$p-rc:run\",\"\"); }"
  dep "$bh" "$p-rl:run" "kind=action&$SPIN&calls=$p-rc:run" \
    "function invoke(i){ $(wait_src "$p-g2") try { return compose(\"$p-rc:run\",\"\"); } catch(e) { return \"refused\"; } }"
  gate "$ch" "$p-g1" 1; gate "$ch" "$p-g2" 1
  ctl "[$p] the tree composes twice" says child+child "$bh" "$p-rt:run"
  ctl "[$p] and its write fires sam's hook" prop_is "$p-rm" n 1
  ctl "[$p] bob's own tree composes sam's verb" says child "$bh" "$p-rl:run"
  gate "$ch" "$p-g1" 0; gate "$ch" "$p-g2" 0
  req -H "$sh" -X POST -H 'Prefer: respond-async' -H "$JA" -d '{}' "$B/act/$p-ra:run"
  op="$(tr -d '\r' <"$HDR" | awk 'tolower($1)=="location:"{print $2}')"; op="${op#*/operations/}"
  ctl "[$p] sam's operation is accepted" test "$ST" = 202
  ctl "[$p] and runs" op_is "$sh" "$op" false
  call_bg "$bh" "$p-rt:run" "$f.tree"; tree=$CPID
  sleep 2   # nothing shows that a held call has begun; one that had not would be refused below
  refuse "$p-rsam" signed_out "$sh"
  during "[$p] bob's call into sam's verb is still running" test_host_running "$tree"
  during "[$p] a new one is refused" post_owner_refused "$bh" "$p-rc:run"
  during "[$p] sam's operation has not finished" prop_is "$p-ra" n ''
  call_bg "$bh" "$p-rl:run" "$f.late"; late=$CPID
  gate "$ch" "$p-g1" 1
  during "[$p] the tree that began before composes to its end" answered "$f.tree" 'child+child 200'
  during "[$p] and its write fired sam's hook" prop_is "$p-rm" n 2
  during "[$p] sam's operation finishes" prop_is "$p-ra" n 1
  [ "$IN" = 0 ] || sleep 2   # as above, for bob's own tree
  allow "$p-rsam" signed_in "$sh"
  back "[$p] the operation's result is there" op_is "$sh" "$op" true
  back "[$p] bob's own tree is still running" test_host_running "$late"
  gate "$ch" "$p-g2" 1
  back "[$p] and keeps the list it began with" answered "$f.late" 'refused 200'
  back "[$p] a new one composes sam's verb" says child "$bh" "$p-rl:run"
  wait "$tree" "$late" 2>/dev/null
}
op_is() { req -H "$1" "$B/operations/$2"; [ "$ST" = 200 ] && [ "$(printf '%s' "$BODY" | jq -r .done)" = "$3" ]; }

# ---- 9. nothing is deleted ---------------------------------------------------------------------------------------------------
view() { # HEADER PATH...: what this caller reads, one line each
  local h="$1" x; shift; for x in "$@"; do get "$h" "$x"; printf '%s %s %s\n' "$x" "$ST" "$BODY"; done
}
same_view() { [ "$(view "${@:2}")" = "$1" ]; }
c9_kept() {
  local p="$1" sh bh ch mine theirs sid; local own others
  say "[$p] 9 nothing is deleted"
  sh="$(bearer "$(mint "$p-ksam")")"; bh="$(bearer "$(mint "$p-kbob")")"; ch="$(bearer "$(mint "$p-carol")")"
  mkobj "$sh" "$p-ko"; mkobj "$sh" "$p-kp" '"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}'; mkobj "$ch" "$p-kc"
  dep "$sh" "$p-ko:plain" kind=action "$(say_src plain)"; dep "$sh" "$p-ko:own" 'kind=action&runs_as=owner' "$(say_src own)"
  dep "$ch" "$p-kc:run" "kind=action&calls=$p-ko:plain" "$(pass_src "$p-ko:plain")"
  grant "$sh" "$p-kbob"
  register "$sh" schedules "{\"target\":\"$p-ko:plain\",\"intervalSeconds\":3600}"; sid="$RID"
  own=("$p-ko" "$p-kp" "$p-ko?meta=policy" "$p-kp?meta=policy" "$p-ko:plain/code" "$p-ko:plain/policy" "$p-ko:plain/meta" "$p-ko:own/code" "$p-ko:own/policy" "$p-ko:own/meta" "tokens/grants/$GID" "schedules/$sid")
  others=("$p-ko" "$p-kp" "$p-ko:plain/meta" "$p-ko:own/meta")
  mine="$(view "$sh" "${own[@]}")"; theirs="$(view "$bh" "${others[@]}")"
  ctl "[$p] sam reads all of it" test "$(printf '%s\n' "$mine" | grep -c ' 200 ')" = "${#own[@]}"
  ctl "[$p] sam's ordinary verb runs for bob" says plain "$bh" "$p-ko:plain"
  ctl "[$p] and composed by carol's" says plain "$bh" "$p-kc:run"
  refuse "$p-ksam" signed_out "$sh"
  during "[$p] bob reads what he read before" same_view "$theirs" "$bh" "${others[@]}"
  during "[$p] sam's ordinary verb runs for bob" says plain "$bh" "$p-ko:plain"
  during "[$p] and for anonymous" says plain 'X-None: 1' "$p-ko:plain"
  during "[$p] and composed by carol's" says plain "$bh" "$p-kc:run"
  allow "$p-ksam" signed_in "$sh"
  back "[$p] sam's objects, verbs, policies, grant and schedule read as before" same_view "$mine" "$sh" "${own[@]}"
  back "[$p] the owner-run verb runs" says own "$bh" "$p-ko:own"
}

# ---- 10. a list that cannot be read --------------------------------------------------------------------------------------------
errors_in_log() { grep -ac '"level":"ERROR"' "$LOG"; }
more_errors() { [ "$(errors_in_log)" -gt "$1" ]; }
c10_list_faults() {
  local p="$1" list h ch fault e; shift
  say "[$p] 10 a list that cannot be read"
  start_host "$@" RESTACT_LOG_FORMAT=json || return
  list="$DATA/d/refused-subjects.json"
  for fault in damaged unreadable gone; do
    [ "$fault" = unreadable ] && [ "$(id -u)" = 0 ] && { say "[$p] root reads every file: the unreadable case is skipped"; continue; }
    h="$(bearer "$(mint "$p-l$fault")")"; ch="$(bearer "$(mint "$p-carol")")"
    ctl "[$p] $fault: signs in" signed_in "$h"
    refuse "$p-l$fault" signed_out "$h"
    restart_host "$@" RESTACT_LOG_FORMAT=json || return
    signed_out "$h"; during "[$p] $fault: a restarted server refuses the first request" test "$ST" = 401
    e="$(errors_in_log)"
    if [ "$IN" = 1 ]; then
      cp -p "$list" "$RUN_DIR/list.good" || bad "[$p] $fault: the list is not at refused-subjects.json"
      case "$fault" in
        damaged) printf '{' >"$list" ;;
        unreadable) chmod 000 "$list" ;;
        gone) rm -f "$list" ;;
      esac
    fi
    during "[$p] $fault: the server logs an error for the read" more_errors "$e"
    signed_out "$h"; during "[$p] $fault: and still refuses" test "$ST" = 401
    [ "$IN" = 0 ] || sleep 5   # a quiet window: two more reads fail in it
    signed_out "$h"; during "[$p] $fault: after more failed reads too" test "$ST" = 401
    during "[$p] $fault: somebody else signs in" signed_in "$ch"
    [ "$IN" = 0 ] || { rm -f "$list"; cp -p "$RUN_DIR/list.good" "$list"; }
    allow "$p-l$fault" signed_in "$h"
    back "[$p] $fault: once the list is whole, a change applies again" signed_in "$h"
  done
}

# ---- 11. PostgreSQL ----------------------------------------------------------------------------------------------------------------
pg_sql() { # one SQL statement, as scripts/postgres-test.sh runs it
  if command -v psql >/dev/null 2>&1; then psql "$PG_URL" -qtAc "$1" 2>&1
  else docker run --rm --network host postgres:16@sha256:8c56a5f8982cf54400049fdfa1887ac6c3894f9a3c2e1c96646a69a7b9751084 psql "$PG_URL" -qtAc "$1" 2>&1; fi
}
on_both() { B=$B1; "$@" || return 1; B=$B2; "$@" || { B=$B1; return 1; }; B=$B1; }
c11_two_servers() {
  local p="$1" sh bh; shift
  say "[$p] 11 two servers, one command"
  start_host "$@" || return
  launch "127.0.0.1:$PORT2" "$RUN_DIR/host2.log" "$@"; HOST2=$LAUNCHED; test_host_adopt "$HOST2" "$PORT2"
  await_host "$B2" "$HOST2" || return
  sh="$(bearer "$(mint "$p-tsam")")"; bh="$(bearer "$(mint "$p-tbob")")"
  mkobj "$sh" "$p-tv"; dep "$sh" "$p-tv:run" 'kind=action&runs_as=owner' "$(say_src ran)"
  ctl "[$p] sam signs in on both" on_both signed_in "$sh"
  ctl "[$p] sam's owner-run verb runs on both" on_both says ran "$bh" "$p-tv:run"
  refuse "$p-tsam" on_both signed_out "$sh"
  during "[$p] sam's owner-run verb is refused on both" on_both post_owner_refused "$bh" "$p-tv:run"
  during "[$p] bob signs in on both" on_both signed_in "$bh"
  allow "$p-tsam" on_both signed_in "$sh"
  back "[$p] sam's owner-run verb runs on both" on_both says ran "$bh" "$p-tv:run"
}
# A table lock parks every pooled connection, so only a read outside the pool can bring the refusal.
pool_is_busy() { get "$1" tokens/grants; [ "$ST" = 000 ] || [ "$ST" = 503 ]; }
lock_held() { [ "$(pg_sql "SELECT count(*) FROM pg_locks l JOIN pg_class c ON c.oid = l.relation WHERE c.relname = 'object_attrs' AND l.mode = 'AccessExclusiveLock' AND l.granted")" = 1 ]; }
c11_flood() {
  local p="$1" sh bh lk; shift
  say "[$p] 11 a pool with no free connection does not delay a refusal"
  start_host "$@" RESTACT_PG_POOL_SIZE=2 || return
  sh="$(bearer "$(mint "$p-fsam")")"; bh="$(bearer "$(mint "$p-fbob")")"; mkobj "$bh" "$p-fo"
  ctl "[$p] a grants list is answered" gets 200 "$bh" tokens/grants
  pg_sql "SET application_name = 'refuse-subject-flood'; BEGIN; LOCK TABLE object_attrs IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(25); COMMIT" >/dev/null &
  lk=$!; BG+=("$lk")
  ctl "[$p] the lock is held" lock_held
  for _ in 1 2 3 4 5 6; do curl -gs --max-time 40 -o /dev/null -H "$sh" "$B/act/$p-fo" & BG+=("$!"); done
  MAXT=2
  ctl "[$p] sam's requests hold every pooled connection" pool_is_busy "$bh"
  refuse "$p-fsam" signed_out "$sh"
  during "[$p] while the pool was still busy" pool_is_busy "$bh"
  during "[$p] and the lock still held" lock_held
  pg_sql "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = 'refuse-subject-flood'" >/dev/null
  wait "$lk" 2>/dev/null; MAXT=30
  allow "$p-fsam" signed_in "$sh"
  back "[$p] sam reads" gets 200 "$sh" "$p-fo"
}

# ---- the legs ------------------------------------------------------------------------------------------------------------------------
legs() { # LABEL [KEY=VAL...]
  local p="$1"; shift
  start_host "$@" || return 1
  c1_sign_in "$p"; c2_delegation "$p"; c3_registrations "$p"; c4_hooks "$p"; c5_owner_run "$p"; c6_installed "$p"
  if [ -n "$PG_ONLY" ]; then c11_two_servers "$p" "$@"; c11_flood "$p" "$@"; return 0; fi
  c7_streams "$p"; c8_running "$p"; c9_kept "$p"
  c3_quota "$p" "$@"; c10_list_faults "$p" "$@"
}
start_jwks
if [ -n "$PG_ONLY" ]; then
  say "PostgreSQL, in-process";        legs rpg
  say "PostgreSQL, process isolation"; legs rpgi RESTACT_ISOLATION=process
else
  say "In-process";              legs rin
  say "Under process isolation"; legs riso RESTACT_ISOLATION=process
fi

say "Results: $PASS passed, $FAIL failed"
[ "$PASS" -ge 60 ] || { echo "only $PASS assertions passed: the controls did not run" >&2; exit 1; }
[ "$FAIL" = 0 ] || exit 1
