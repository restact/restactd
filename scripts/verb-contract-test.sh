#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Verb-boundary contract cells that need their own host configuration, grouped so hosts are shared where the
# configuration is the same. Each group is independent: a host that fails to boot fails its group and the run
# goes on to the summary.
#   unauthenticated hosts (in-process, process isolation, atomic-invocation), sharing one boot per backend:
#     object path cap (1024 bytes, data plane and verb tier, events at the cap), the depth limit on a new object's
#     path (32 segments), the playground CORS preset
#     (ADR-0194), queued promise work in a JS verb (ADR-0024)
#   HS256 hosts (in-process, process isolation, atomic-invocation, both): only the host attests host codes
#     (ADR-0147), and the invocation write scope (ADR-0187): the direct cells on every backend and consistency
#     level, async/idempotency/mcp on the two plain legs, the conformance group under atomic-invocation, a
#     typed connector refused before anything is sent
#   a real quota 429 keeps Retry-After, on both backends
#   a deployment record whose code blob is gone or damaged is fenced under process isolation (#1769)
#   the off switch for HTTP-shaped verbs (ADR-0161 D2-D4): a stored HTTP verb, hook, composition and accessor
#     after a restart with the switch off, both backends
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v shasum >/dev/null 2>&1 || export PATH="$PATH:/usr/bin/core_perl"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy (restact#342)
command -v openssl >/dev/null 2>&1 || { echo "skip: needs openssl to mint JWTs"; exit 0; }
PASS=0; FAIL=0; HOST=; DATA=; ORIGIN_PID=; run_dir_init verb-contract; LOG="$RUN_DIR/host.log"
HDR="$RUN_DIR/resp.hdr"; BODYF="$RUN_DIR/resp.body"; CONF_OUT="$RUN_DIR/conformance.out"; EVF="$RUN_DIR/events.out"
ATT_PROBE=examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm
PC_PROBE=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
PROBE=examples/obj-probe-wscope-sdk/target/wasm32-wasip2/release/obj_probe_wscope_sdk.wasm
PROBE_EVENT=examples/obj-probe-sdk/target/wasm32-wasip2/release/obj_probe_sdk.wasm   # the publish cell's probe (imports event)
BYTES=examples/bytes-sdk/target/wasm32-wasip2/release/bytes_sdk.wasm
WC=examples/word-count/target/wasm32-wasip1/release/word_count.wasm
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
HOOK=examples/lifecycle-hook/target/wasm32-wasip1/release/lifecycle_hook.wasm
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER="${RESTACT_PY_RUNNER_WASM:-examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"
SECRET="verb-contract-secret-$$-padding-to-32-bytes"
FIELD=Restact-Write-Scope
JA='Content-Type: application/json'
JSCT='Content-Type: text/javascript'
# A composer: the first word of its input is the route to compose, the rest is that call's input.
COMPOSER='function invoke(i){ var w = i.split(" "); return compose(w[0], w.slice(1).join(" ")); }'
# The origin list that make run presets, which the playground needs across origins.
PG1=http://127.0.0.1:9160
PG2=http://localhost:9160
OTHER=http://127.0.0.1:9161

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d: wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d: wanted *$w*, got '$g'";; esac; }
nbody(){ local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d: must not contain *$w*, got '$g'";; *) ok "$d";; esac; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
# Both users carry identity:disclose so set-subject is not refused for want of consent (ADR-0181).
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp,\"scope\":\"identity:disclose\"}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }
A="$(mint alice)"; BT="$(mint bob)"
AH="Authorization: Bearer $A"; BH="Authorization: Bearer $BT"
FA=(-H "$AH"); FBOB=(-H "$BH")

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; test_host_kill_port; [ -n "$DATA" ] && rm -rf "$DATA"; [ -n "$ORIGIN_PID" ] && kill "$ORIGIN_PID" 2>/dev/null; run_dir_finish "$rc"; }
trap cleanup EXIT

HAVE_JS=0; [ -f "$JS_RUNNER" ] && HAVE_JS=1
if [ "$HAVE_JS" = 0 ] && [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then echo "RESTACT_REQUIRE_JS=1 but $JS_RUNNER is not built (scripts/build-js-runner.sh)"; exit 2; fi
[ -x ./target/debug/restactd ] || { echo "build first: cargo build -p restactd -p restact-conformance" >&2; exit 1; }

HOSTENV=(RESTACT_OBJECT_BINDING=implicit RESTACT_JS_RUNNER_WASM="$JS_RUNNER")
# boot_same [KEY=VAL...]: a host on the current $DATA, so a restart reloads what the last one stored.
boot_same() {
  stop_host
  curl -sf "$B/healthz" >/dev/null 2>&1 && { bad "something already answers on $B; refusing to reuse it"; return 1; }
  env RESTACT_DATA_DIR="$DATA" "${HOSTENV[@]}" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  case " $* " in *RESTACT_ISOLATION=process*) test_host_adopt "$HOST" ;; esac
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; kill -0 "$HOST" 2>/dev/null || break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}
boot() { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-verb-contract.XXXXXX")"; boot_same "$@"; }
# Each HS256 group gets the environment its checks need and no other: the attested-codes cells set the tick variable (and
# read the host's environment back) so the guest is shown not to see it; the write-scope cells need MCP on and the caller shares lifted.
# rmcp=trace asks for the MCP library's message dumps, which the host never writes (the fd cells read the log).
ATT_ENV=(RESTACT_JWT_SECRET="$SECRET" RESTACT_MCP=1 RESTACT_LOG='warn,restactd=info,restact.=info,rmcp=trace' RESTACT_JS_MAX_TICKS=1 RESTACT_PY_RUNNER_WASM="$PY_RUNNER")
WS_ENV=(RESTACT_JWT_SECRET="$SECRET" RESTACT_MCP=1 RESTACT_MAX_INFLIGHT_ANONYMOUS=off RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL=off)
start_att() { boot "${ATT_ENV[@]}" "$@"; }
start_ws() { boot "${WS_ENV[@]}" "$@"; }
# The preset make run sets, read from the Makefile so a change there is what is exercised.
PRESET="$(sed -n '/^run:/,/^$/p' Makefile | grep -o 'RESTACT_CORS_ALLOW_ORIGIN=[^ ]*' | head -1 | cut -d= -f2-)"
if [ "$PRESET" = "$PG1,$PG2" ]; then ok "make run presets $PRESET"; else bad "make run presets '$PRESET', wanted $PG1,$PG2"; PRESET="$PG1,$PG2"; fi

# ---- object path cap -------------------------------------------------------------------------------
# refused DESC CURL-ARGS...: 400, restact_code invalid-input, the detail names 1024, and the path is not echoed.
refused() {
  local d="$1"; shift; local out c g
  out="$(curl -gs -w '\n%{http_code}' "$@")"; c="${out##*$'\n'}"; g="${out%$'\n'*}"
  if [ "$c" = 400 ] && case "$g" in *invalid-input*) true;; *) false;; esac && case "$g" in *1024*) true;; *) false;; esac && [ "${#g}" -lt 600 ]; then
    ok "$d (400 invalid-input naming 1024)"
  else bad "$d - wanted 400 invalid-input naming 1024 and no echoed path, got $c: ${g:0:200}"; fi
}
want() { case "$3" in *"$2"*) ok "$1";; *) bad "$1 - wanted *$2*, got '$3'";; esac; }
# poll_file FILE PATTERN: wait up to 15 s for a capture file to contain PATTERN.
poll_file() {
  local end=$(($(mono_s) + 15))
  until grep -aq "$2" "$1" 2>/dev/null; do [ "$(mono_s)" -ge "$end" ] && return 1; sleep 0.1; done
}

# path_of PREFIX LEN: an ASCII path of exactly LEN bytes under PREFIX, 64-byte segments after a first
# segment that takes the remainder (no segment nears a file-name limit, none is empty).
path_of() {
  local pre="$1" len="$2" rest full pad p i seg
  rest=$((len - ${#pre})); full=$((rest / 64)); pad=$((rest % 64))
  p="$pre$(printf 'x%.0s' $(seq 1 "$pad") 2>/dev/null)"; [ "$pad" = 0 ] && p="$pre"
  seg="/$(printf 'y%.0s' $(seq 1 63))"
  for ((i = 0; i < full; i++)); do p="$p$seg"; done
  printf '%s' "$p"
}

run_probe() { curl -gs -X POST -H 'Content-Type: text/plain' --data-binary "$2" "$B/act/$1:wrun"; }

pc_matrix() {
  local p="$1" t pol long at huge g
  t="pc$p$$"; pol='"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}'
  long="$(path_of "$t-over" 1025)"; at="$(path_of "$t-at" 1024)"; huge="$(path_of "$t-huge" 4096)"

  say "[$p] over the cap: every data-plane method is 400"
  refused "[$p] PUT 1025 bytes" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$long"
  refused "[$p] GET 1025 bytes" "$B/act/$long"
  refused "[$p] PATCH 1025 bytes" -X PATCH -H "$JA" -d '{"k":"v"}' "$B/act/$long"
  refused "[$p] DELETE 1025 bytes" -X DELETE "$B/act/$long"
  refused "[$p] PUT 4096 bytes" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$huge"
  refused "[$p] binary PUT 1025 bytes" -X PUT -H 'Content-Type: image/png' --data-binary 'bytes' "$B/act/$long"

  say "[$p] multi-byte characters count in bytes"
  refused "[$p] PUT of 600 two-byte characters" -X PUT -H "$JA" -d '{"k":"v"}' \
    "$B/act/$t-mb/$(printf '%%C3%%A9%.0s' $(seq 1 200))/$(printf '%%C3%%A9%.0s' $(seq 1 200))/$(printf '%%C3%%A9%.0s' $(seq 1 200))/$(printf '%%C3%%A9%.0s' $(seq 1 100))"

  say "[$p] exactly 1024 bytes: create, change, event, delete (plain object and anchor)"
  for kind in plain anchor; do
    local path b1='{"k":"1"}'
    path="$(path_of "$t-$kind" 1024)"
    if [ "$kind" = anchor ]; then b1="{\"k\":\"1\",$pol}"; fi
    code "[$p] $kind: PUT creates" 201 -X PUT -H "$JA" -d "$b1" "$B/act/$path"
    # The topic is readable only while the object exists: subscribe from the first event, then change and delete.
    : >"$EVF"
    ( curl -gs -N -m 30 -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/$path" >"$EVF" ) & rd=$!
    sleep 0.5
    code "[$p] $kind: PUT changes" 204 -X PUT -H "$JA" -d '{"k":"2"}' "$B/act/$path"
    want "[$p] $kind: GET reads it back" '"k":"2"' "$(curl -gs "$B/act/$path")"
    # A stream that has not read its pre-delete events loses them once the delete reaches its node (ADR-0156 D6).
    poll_file "$EVF" '^event: onChange' \
      || bad "[$p] $kind: the stream showed no onChange within 15s of the change, so the delete would race it"
    code "[$p] $kind: DELETE removes it" 204 -X DELETE "$B/act/$path"
    code "[$p] $kind: it is gone" 404 "$B/act/$path"
    poll_file "$EVF" '^event: onDelete'   # the stream stays open after a delete, so stop it once the onDelete is in
    kill "$rd" 2>/dev/null; wait "$rd" 2>/dev/null
    for e in onCreate onChange onDelete; do
      grep -aq "^event: $e" "$EVF" && ok "[$p] $kind: the $e event reached the same-named topic" || bad "[$p] $kind: no $e event on the 1024-byte topic: $(head -c 200 "$EVF" | tr '\n' ' ')"
    done
  done

  say "[$p] a verb route bound to an object, and the verb tier"
  code "[$p] deploy the probe as $t/{id}:wrun" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$PC_PROBE" "$B/act/modules?verb=$t/%7Bid%7D:wrun&kind=action&exec=public&object=allow&$WALL"
  vover="$t/$(printf 'z%.0s' $(seq 1 $((1025 - ${#t} - 1))))"; vat="$t/$(printf 'z%.0s' $(seq 1 $((1024 - ${#t} - 1))))"
  code "[$p] control: the deployed verb runs on a 1024-byte object" 200 -X POST -d 'set k v' "$B/act/$vat:wrun"
  refused "[$p] POST a verb route on a 1025-byte object" -X POST -d 'set k v' "$B/act/$vover:wrun"
  code "[$p] seed $t/home" 201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/$t/home"
  g="$(run_probe "$t/home" "multi
setat $long k v
setbytesat $long text/plain x
getat $long k
setat $at k v
getat $at k
setbytesat $at text/plain x")"
  want "[$p] set-at over the cap is invalid-input"        'ERR:invalid-input:' "$(printf '%s\n' "$g" | sed -n 1p)"
  want "[$p] set-bytes-at over the cap is invalid-input"  'ERR:invalid-input:' "$(printf '%s\n' "$g" | sed -n 2p)"
  want "[$p] ...naming the cap"                           '1024' "$(printf '%s\n' "$g" | sed -n 1p)"
  want "[$p] get-at over the cap sees nothing"            '<none>' "$(printf '%s\n' "$g" | sed -n 3p)"
  want "[$p] control: set-at at the cap works"            'ok' "$(printf '%s\n' "$g" | sed -n 4p)"
  want "[$p] control: get-at at the cap reads it"         'v' "$(printf '%s\n' "$g" | sed -n 5p)"
  want "[$p] control: set-bytes-at at the cap works"      'ok' "$(printf '%s\n' "$g" | sed -n 6p)"
}


# ---- object path depth (restactd#2334) ----------------------------------------------------------------
# deep_of ROOT N: a path of exactly N segments under ROOT.
deep_of() { local p="$1" i; for ((i = 1; i < $2; i++)); do p="$p/s"; done; printf '%s' "$p"; }
# too_deep DESC CURL-ARGS...: 400 invalid-input, the detail names the limit of 32 and not the path.
too_deep() {
  local d="$1"; shift; local out c g
  out="$(curl -gs -w '\n%{http_code}' "$@")"; c="${out##*$'\n'}"; g="${out%$'\n'*}"
  if [ "$c" = 400 ] && case "$g" in *invalid-input*) true;; *) false;; esac \
    && printf '%s' "$g" | grep -Eq '(^|[^0-9a-z])32([^0-9a-z]|$)' && case "$g" in */s/s/*) false;; *) true;; esac; then
    ok "$d (400 invalid-input naming 32)"
  else bad "$d - wanted 400 invalid-input naming 32 and no path, got $c: ${g:0:200}"; fi
}
# line_too_deep DESC LINE: the same for one line of the probe's answer.
line_too_deep() {
  case "$2" in
    ERR:invalid-input:*32*) case "$2" in */s/s/*) bad "$1 - the refusal echoes the path";; *) ok "$1";; esac;;
    *) bad "$1 - wanted ERR:invalid-input naming 32, got '${2:0:200}'";;
  esac
}
dp_deploy() { code "$1" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$PC_PROBE" "$B/act/modules?verb=$2/%7Bid%7D:wrun&kind=action&exec=public&object=allow&$WALL"; }

depth_cells() {
  local p="$1" t at over bin g route
  t="dp$p$$"; at="$(deep_of "$t-at" 32)"; over="$(deep_of "$t-over" 33)"; bin="$(deep_of "$t-bin" 33)"

  say "[$p] a new object deeper than 32 segments is refused on the data plane"
  too_deep "[$p] PUT of 33 segments" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$over"
  too_deep "[$p] binary PUT of 33 segments" -X PUT -H 'Content-Type: image/png' --data-binary 'bytes' "$B/act/$bin"
  code "[$p] the refused object was not stored" 404 "$B/act/$over"
  code "[$p] the refused binary object was not stored" 404 "$B/act/$bin"
  code "[$p] control: PUT of 32 segments creates" 201 -X PUT -H "$JA" -d '{"k":"1"}' "$B/act/$at"
  code "[$p] control: and changes" 204 -X PUT -H "$JA" -d '{"k":"2"}' "$B/act/$at"
  code "[$p] control: and deletes" 204 -X DELETE "$B/act/$at"

  say "[$p] a verb creating another object deeper than 32 segments is refused"
  dp_deploy "[$p] deploy the probe as $t/{id}:wrun" "$t"
  code "[$p] seed $t/home" 201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/$t/home"
  g="$(run_probe "$t/home" "multi
setat $over k v
setbytesat $bin text/plain x
setat $at k v
setat /$over k v")"
  line_too_deep "[$p] set-at of 33 segments" "$(printf '%s\n' "$g" | sed -n 1p)"
  line_too_deep "[$p] set-bytes-at of 33 segments" "$(printf '%s\n' "$g" | sed -n 2p)"
  want "[$p] control: set-at of 32 segments" 'ok' "$(printf '%s\n' "$g" | sed -n 3p)"
  line_too_deep "[$p] set-at of 33 segments behind a leading slash" "$(printf '%s\n' "$g" | sed -n 4p)"
  code "[$p] set-at stored nothing" 404 "$B/act/$over"
  code "[$p] set-bytes-at stored nothing" 404 "$B/act/$bin"

  say "[$p] a verb creating the object it is bound to, deeper than 32 segments, is refused"
  route="$(deep_of "$t-bound" 32)"
  dp_deploy "[$p] deploy the probe on a 33-segment route" "$route"
  g="$(run_probe "$route/x" "multi
set k v")"
  line_too_deep "[$p] set on the bound object of 33 segments" "$(printf '%s\n' "$g" | sed -n 1p)"
  code "[$p] the bound write stored nothing" 404 "$B/act/$route/x"
  route="$(deep_of "$t-boundat" 31)"
  dp_deploy "[$p] control: deploy the probe on a 32-segment route" "$route"
  want "[$p] control: set on the bound object of 32 segments" 'ok' "$(run_probe "$route/x" "multi
set k v")"
  body "[$p] control: it is stored" '"k":"v"' "$B/act/$route/x"
}

# ---- playground CORS preset ------------------------------------------------------------------------
# hdrs <curl args>: the response head with header names lower-cased and CR stripped.
hdrs() { curl -gs -o /dev/null -D - "$@" | tr -d '\r' | awk -F: 'NF>1 && !/^HTTP/ {n=tolower($1); sub(/^[^:]*:/, ""); print n ":" $0; next} {print}'; }
header() { printf '%s\n' "$1" | awk -F: -v h="$2" '$1==h {sub(/^[^:]*: */, ""); print; exit}'; }
status() { printf '%s\n' "$1" | head -1 | awk '{print $2}'; }

# expose_lists_registry <desc> <head>: Expose-Headers names every registry response row bound by the features the host
# advertises (registries/cors-header-fields.md), `Allow` included, and `Content-Disposition`, listed on every host.
expose_lists_registry() {
  local d="$1" head="$2" ex feats want f row
  ex="$(header "$head" access-control-expose-headers | tr 'A-Z' 'a-z' | tr -d ' ')"
  # Without the feature list the bound rows would be skipped and the cell would pass.
  feats="$(curl -gsf -m 5 "$B/.well-known/restact")" && case "$feats" in *'"features"'*) ;; *) false ;; esac ||
    { bad "$d — no discovery document, so the bound rows cannot be checked"; return; }
  want="etag location retry-after link allow www-authenticate content-disposition"
  for row in restact-compute-units:invocation-compute-units restact-write-scope:invocation-write-scope restact-read-set:targeted-invalidation \
    restact-read-set-coarse:targeted-invalidation restact-webhook-replay:webhook-verification; do
    case "$feats" in *"\"${row#*:}\""*) want="$want ${row%:*}" ;; esac
  done
  for f in $want; do
    case ",$ex," in *,"$f",*) ok "$d exposes $f" ;; *) bad "$d — Expose-Headers lacks $f: $ex" ;; esac
  done
}

pg_matrix() {
  local p="$1" o h
  for o in "$PG1" "$PG2"; do
    say "[$p] preflight from $o"
    h="$(hdrs -X OPTIONS -H "Origin: $o" -H 'Access-Control-Request-Method: POST' -H 'Access-Control-Request-Headers: content-type' "$B/act/modules")"
    [ "$(header "$h" access-control-allow-origin)" = "$o" ] && ok "[$p] preflight admitted for $o" || bad "[$p] preflight not admitted for $o: $h"
    case "$(header "$h" access-control-allow-methods)" in *POST*) ok "[$p] preflight allows POST" ;; *) bad "[$p] preflight does not allow POST: $h" ;; esac
    case "$(header "$h" access-control-allow-headers | tr 'A-Z' 'a-z')" in *content-type*) ok "[$p] preflight allows content-type" ;; *) bad "[$p] preflight does not allow content-type: $h" ;; esac
    case "$(header "$h" access-control-allow-methods)" in *HEAD*) ok "[$p] preflight allows HEAD" ;; *) bad "[$p] preflight does not allow HEAD: $h" ;; esac
  done

  say "[$p] a refusal carries the same lists"
  local ok_h no_h
  ok_h="$(hdrs -H "Origin: $PG1" "$B/.well-known/restact")"
  no_h="$(hdrs -H "Origin: $PG1" "$B/act/pgabsent$p/x")"
  [ "$(status "$no_h")" = 404 ] && [ "$(header "$no_h" access-control-allow-origin)" = "$PG1" ] && ok "[$p] the 404 is readable by $PG1" || bad "[$p] 404 not readable: $no_h"
  [ -n "$(header "$no_h" access-control-expose-headers)" ] && [ "$(header "$no_h" access-control-expose-headers)" = "$(header "$ok_h" access-control-expose-headers)" ] \
    && ok "[$p] the 404 exposes the list the 200 does" || bad "[$p] expose lists differ: $ok_h // $no_h"

  say "[$p] deploy and invoke from $PG1"
  local xo=(-H "Origin: $PG1" -H 'Sec-Fetch-Site: cross-site')
  h="$(hdrs "${xo[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "playground-ok"; }' "$B/act/modules?verb=pg:hello&kind=function&lang=text/javascript&$WALL")"
  [ "$(status "$h")" = 201 ] && ok "[$p] cross-origin deploy of a function -> 201" || bad "[$p] cross-origin deploy of a function: $h"
  [ "$(header "$h" access-control-allow-origin)" = "$PG1" ] && ok "[$p] the deploy answer carries the origin" || bad "[$p] the deploy answer lacks Access-Control-Allow-Origin: $h"
  code "[$p] cross-origin deploy of an action -> 201" 201 "${xo[@]}" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ obj.setAt("witness/"+i, "saw", "1"); return "acted"; }' \
    "$B/act/modules?verb=pg/%7Bid%7D:poke&kind=action&lang=text/javascript&$WALL"
  h="$(hdrs "${xo[@]}" "$B/act/pg:hello")"
  [ "$(status "$h")" = 200 ] && ok "[$p] cross-origin function invoke -> 200" || bad "[$p] cross-origin function invoke: $h"
  [ "$(header "$h" access-control-allow-origin)" = "$PG1" ] && ok "[$p] the invoke answer carries the origin" || bad "[$p] the invoke answer lacks Access-Control-Allow-Origin: $h"
  expose_lists_registry "[$p] invoke answer" "$h"
  case "$(curl -gs "${xo[@]}" "$B/act/pg:hello")" in *playground-ok*) ok "[$p] the invoke ran the deployed verb" ;; *) bad "[$p] the invoke did not return the verb's output" ;; esac
  code "[$p] cross-origin action invoke -> 200" 200 "${xo[@]}" -X POST -H 'Content-Type: application/json' --data 'good' "$B/act/pg/a:poke"
  code "[$p] the listed origin's action left its witness" 200 "$B/act/witness/good"

  say "[$p] an unlisted origin"
  local bo=(-H "Origin: $OTHER" -H 'Sec-Fetch-Site: cross-site')
  code "[$p] unlisted origin POST -> 403" 403 "${bo[@]}" -X POST -H 'Content-Type: application/json' --data 'bad' "$B/act/pg/a:poke"
  code "[$p] the refused POST left no witness" 404 "$B/act/witness/bad"
  code "[$p] unlisted origin deploy -> 403" 403 "${bo[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "x"; }' "$B/act/modules?verb=pg:evil&kind=function&lang=text/javascript&$WALL"
  code "[$p] the refused deploy left no verb" 404 "$B/act/pg:evil"
  h="$(hdrs -X OPTIONS -H "Origin: $OTHER" -H 'Access-Control-Request-Method: POST' "$B/act/modules")"
  [ -z "$(header "$h" access-control-allow-origin)" ] && ok "[$p] an unlisted origin's preflight is not admitted" || bad "[$p] an unlisted origin's preflight carries Access-Control-Allow-Origin: $h"
}


# ---- queued promise work in a JS verb --------------------------------------------------------------
# dep <verb> <source> [extra query]
jp_dep() {
  local c; c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H "$JSCT" --data-binary "$2" "$B/act/modules?verb=$1&kind=action&lang=text/javascript&exec=public&object=allow&$WALL${3:-}")"
  case "$c" in 20?) : ;; *) bad "deploy $1 -> $c" ;; esac
}
ST=; BODY=
jp_call() { BODY="$(curl -gs -w '\n%{http_code}' -X POST -H 'Content-Type: text/plain' --data-binary x "$B/act/$1")"; ST="${BODY##*$'\n'}"; BODY="${BODY%$'\n'*}"; }
REFUSAL_SENTENCE='queued promise work the runner does not run'
jp_status() { # label route status code
  jp_call "$2"
  if [ "$ST" = "$3" ] && printf '%s' "$BODY" | grep -q "\"restact_code\":\"$4\""; then ok "$1 -> $3 $4"; else bad "$1: wanted $3 $4, got $ST $BODY"; fi
}
jp_422() { # label route: script-error, and never the refusal sentence
  jp_status "$1" "$2" 422 script-error
  case "$BODY" in *"$REFUSAL_SENTENCE"*) bad "$1: answered the refusal sentence: $BODY" ;; *) ok "$1: not the refusal sentence" ;; esac
}
jp_done() { # label route
  jp_call "$2"
  if [ "$ST" = 200 ] && [ "$BODY" = done ]; then ok "$1 -> 200 done"; else bad "$1: wanted 200 done, got $ST $BODY"; fi
}
jp_obj() { curl -gs "$B/act/$1"; }
jp_has()   { case "$(jp_obj "$2")" in *"$3"*) ok "$1" ;; *) bad "$1: GET $2 lacks $3: $(jp_obj "$2")" ;; esac; }
jp_lacks() { case "$(jp_obj "$2")" in *"$3"*) bad "$1: GET $2 holds $3: $(jp_obj "$2")" ;; *) ok "$1" ;; esac; }

# ---- web globals in a JS verb (restactd#2198) -------------------------------------------------------
# One verb exercises URL, URLSearchParams, structuredClone, TextEncoder/TextDecoder over a binary object, crypto, self,
# navigator and reportError and answers a fixed digest, so a missing name or a wrong result shows as a different body.
wg_cells() {
  local p="$1" src want names
  src="$(cat <<'EOF'
function invoke(i){
  var u = new URL('../c?x=1&y=2#h', 'http://a.test/p/q/r');
  u.searchParams.append('z', '3 4');
  var sp = new URLSearchParams({ b: '2', a: '1' }); sp.sort();
  var cl = structuredClone({ d: new Date(86400000), m: new Map([[1, { k: [1, 2] }]]), u: new Uint8Array(2) });
  var dec = new TextDecoder().decode(obj.getBytes().data);
  var enc = new TextEncoder().encode('é');
  var uuid = crypto.randomUUID();
  return JSON.stringify([u.href, sp.toString(), cl.d.getTime(), cl.m.get(1).k.length, cl.u.length, dec, enc.length,
    /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(uuid), self === globalThis, navigator.userAgent, reportError('digest probe') === undefined]);
}
EOF
)"
  want='["http://a.test/p/c?x=1&y=2&z=3+4#h","a=1&b=2",86400000,2,2,"héllo wörld",2,true,true,"restactd",true]'
  local c; c="$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'héllo wörld' "$B/act/$p/30")"
  if [ "$c" = 201 ]; then ok "[$p] web globals: binary object stored"; else bad "[$p] web globals: binary PUT -> $c"; fi
  jp_dep "$p/{id}:webdigest" "$src"
  jp_call "$p/30:webdigest"
  if [ "$ST" = 200 ] && [ "$BODY" = "$want" ]; then ok "[$p] web globals: the digest of every new global is exact"; else bad "[$p] web globals digest: wanted 200 $want, got $ST $BODY"; fi

  # The set of names a verb sees is the pinned one: the new names are there, the ones left out are not.
  jp_dep "$p/{id}:webnames" 'function invoke(i){ return Object.getOwnPropertyNames(globalThis).sort().join(" "); }'
  jp_call "$p/30:webnames"; names=" $BODY "
  for n in structuredClone URL URLSearchParams self navigator reportError TextEncoder TextDecoder crypto; do
    case "$names" in *" $n "*) ok "[$p] web globals: $n is a verb global" ;; *) bad "[$p] web globals: $n is not a verb global ($ST)" ;; esac
  done
  for n in fetch setTimeout process Buffer EventTarget Event AbortController Blob File Headers WebAssembly; do
    case "$names" in *" $n "*) bad "[$p] web globals: $n must not be a verb global" ;; *) ok "[$p] web globals: $n stays out" ;; esac
  done

  # What an attacker-controlled script must not manage: an uncloneable value is an ordinary script error, a clone that
  # outgrows the heap ends the call uncatchably, and a clone or a query string cannot reach Object.prototype.
  jp_dep "$p/{id}:webfn" 'function invoke(i){ structuredClone(function(){}); return "cloned"; }'
  jp_status "[$p] structuredClone of a function is a script error" "$p/30:webfn" 422 script-error
  jp_dep "$p/{id}:weburlcap" 'function invoke(i){ return new URL("http://a/" + "p".repeat(16384 - 9)).href.length; }'
  jp_call "$p/30:weburlcap"
  if [ "$ST" = 200 ] && [ "$BODY" = 16384 ]; then ok "[$p] web globals: a URL input of 16 KiB parses"; else bad "[$p] web globals: a URL input of 16 KiB: $ST $BODY"; fi
  jp_dep "$p/{id}:weburl" 'function invoke(i){ return new URL("http://a/" + "p".repeat(16384 - 8)).href.length; }'
  jp_status "[$p] a URL input of 16 KiB and one more byte is a script error" "$p/30:weburl" 422 script-error
  jp_dep "$p/{id}:weburlbytes" 'function invoke(i){ return new URL("\u20ac".repeat(5461), "http://a/").href.length; }'
  jp_call "$p/30:weburlbytes"
  if [ "$ST" = 200 ] && [ "$BODY" = 49158 ]; then ok "[$p] web globals: a URL input of 16 KiB of UTF-8 parses"; else bad "[$p] web globals: a URL input of 16 KiB of UTF-8: $ST $BODY"; fi
  jp_dep "$p/{id}:weburlbytesover" 'function invoke(i){ return new URL("\u20ac".repeat(5462), "http://a/").href.length; }'
  jp_status "[$p] a URL input of 16 KiB of UTF-8 and one more character is a script error" "$p/30:weburlbytesover" 422 script-error
  jp_dep "$p/{id}:webidna" 'function invoke(i){ return new URL("http://café.example/").host; }'
  jp_status "[$p] a non-ASCII host is a script error" "$p/30:webidna" 422 script-error
  # A punycode label the idna crate would decode in quadratic time is refused before the parse: a TypeError, not a timeout.
  jp_dep "$p/{id}:webpuny" 'function invoke(i){ var h = "xn--9ca" + "a".repeat(1997); var r = []; try { new URL("http://" + h + "/"); } catch (e) { r.push(e.name + ":" + e.message); } r.push(String(URL.canParse("http://" + h + "/"))); var u = new URL("http://a/"); try { u.host = h; } catch (e) { r.push(e.name + ":" + (u.host === "a")); } return r.join("|"); }'
  jp_call "$p/30:webpuny"
  if [ "$ST" = 200 ] && [ "$BODY" = "TypeError:The URL is too long|false|TypeError:true" ]; then ok "[$p] web globals: a 2 KB punycode host is a TypeError, canParse is false and the host setter changes nothing"; else bad "[$p] web globals punycode host: $ST $BODY"; fi
  # The origin of a blob: URL is read from its path, parsed again by the url crate: an inner host the scan refuses is "null", not a decode.
  jp_dep "$p/{id}:webblob" 'function invoke(i){ var h = "xn--9ca" + "a".repeat(1997); var m = Array(12).fill("xn--9ca" + "a".repeat(999)).join("."); return [new URL("blob:http://" + h + "/").origin, new URL("blob:http://" + m + "/").origin, new URL("blob:https://example.com:8443/x").origin].join("|"); }'
  jp_call "$p/30:webblob"
  if [ "$ST" = 200 ] && [ "$BODY" = "null|null|https://example.com:8443" ]; then ok "[$p] web globals: the origin of a blob URL with a 2 KB punycode host is null and an ordinary one is kept"; else bad "[$p] web globals blob origin: $ST $BODY"; fi
  jp_dep "$p/{id}:webheap" 'function invoke(i){ var a = new ArrayBuffer(4194304); var kept = []; try { for (var k = 0; k < 40; k++) kept.push(structuredClone(a)); } catch (e) { return "caught"; } return "done"; }'
  jp_status "[$p] clones that outgrow the heap end the call" "$p/30:webheap" 507 memory-limit
  # Heap growth the runner holds in Rust ends the call at the script heap's own cap, not at the host's outer limit.
  jp_dep "$p/{id}:webheaplist" 'function invoke(i){ var p = new URLSearchParams(); var v = "v".repeat(1048576); for (var k = 0; k < 40; k++) p.append("a", v); return "done"; }' '&fuel=4000000000'
  jp_status "[$p] a list that outgrows the heap ends the call" "$p/30:webheaplist" 507 memory-limit
  case "$BODY" in *"script heap limit exceeded"*) ok "[$p] web globals: a growing list is stopped by the script heap limit" ;; *) bad "[$p] web globals: a growing list was stopped elsewhere: $BODY" ;; esac
  # Many URLs kept alive end at the script heap's cap: a URL is held by the memory its parse needed, not by its length.
  jp_dep "$p/{id}:webheapurl" 'function invoke(i){ var us = []; for (var k = 0; k < 1000; k++) us.push(new URL("http://a/" + "\u20ac".repeat(5000) + k)); return "kept" + us.length; }' '&fuel=4000000000'
  jp_status "[$p] URLs that outgrow the heap end the call" "$p/30:webheapurl" 507 memory-limit
  case "$BODY" in *"script heap limit exceeded"*) ok "[$p] web globals: retained URLs are stopped by the script heap limit" ;; *) bad "[$p] web globals: retained URLs were stopped elsewhere: $BODY" ;; esac
  # A setter or a linked append that could pass the href limit is a TypeError that changes nothing.
  jp_dep "$p/{id}:webhrefset" 'function invoke(i){ var u = new URL("http://a/"); u.pathname = "\u20ac".repeat(5461); var b = u.href; try { u.search = "\u20ac".repeat(1000); } catch (e) { return e.name + ":" + (u.href === b); } return "noerror"; }'
  jp_call "$p/30:webhrefset"
  if [ "$ST" = 200 ] && [ "$BODY" = "TypeError:true" ]; then ok "[$p] web globals: a setter past the href limit is a TypeError and changes nothing"; else bad "[$p] web globals href setter: $ST $BODY"; fi
  jp_dep "$p/{id}:webhrefappend" 'function invoke(i){ var u = new URL("http://a/"); u.pathname = "\u20ac".repeat(5461); var b = u.href, sp = u.searchParams; try { sp.append("q", "v".repeat(12000)); } catch (e) { return e.name + ":" + (u.href === b) + ":" + sp.size; } return "noerror"; }'
  jp_call "$p/30:webhrefappend"
  if [ "$ST" = 200 ] && [ "$BODY" = "TypeError:true:0" ]; then ok "[$p] web globals: a linked append past the href limit is a TypeError and changes nothing"; else bad "[$p] web globals linked append: $ST $BODY"; fi
  # A hostile forEach that reports one entry a million times is stopped by the script heap, not by the host's limit.
  jp_dep "$p/{id}:webclonemany" 'function invoke(i){ Set.prototype.forEach = function (cb) { for (var k = 0; k < 1000000; k++) cb(1, 1); }; structuredClone(new Set([1])); return "ok"; }' '&fuel=4000000000'
  jp_status "[$p] a forEach that reports a million entries ends the call" "$p/30:webclonemany" 507 memory-limit
  case "$BODY" in *"script heap limit exceeded"*) ok "[$p] web globals: the clone's collector is stopped by the script heap limit" ;; *) bad "[$p] web globals: the clone's collector was stopped elsewhere: $BODY" ;; esac
  # Error.prepareStackTrace cannot choose the prototype of a cloned error.
  jp_dep "$p/{id}:webcloneproto" 'function invoke(i){ function Fake() {} var r = new RangeError("m"); Error.prepareStackTrace = function (e) { Object.setPrototypeOf(e, Fake.prototype); return ""; }; var c = Reflect.apply(structuredClone, null, [r]); Error.prepareStackTrace = undefined; return String(c instanceof RangeError && !(c instanceof Fake)); }'
  jp_call "$p/30:webcloneproto"
  if [ "$ST" = 200 ] && [ "$BODY" = true ]; then ok "[$p] web globals: a stack-trace hook does not choose a cloned error's prototype"; else bad "[$p] web globals clone prototype: $ST $BODY"; fi
  # A script that replaces Map or Set forEach cannot make the clone leave the runner in a state that traps it.
  jp_dep "$p/{id}:webclonethrow" 'function invoke(i){ Map.prototype.forEach = function (cb) { cb(cb, cb); throw 1; }; try { structuredClone(new Map([[1, 2]])); } catch (e) {} return "ok"; }'
  jp_call "$p/30:webclonethrow"
  if [ "$ST" = 200 ] && [ "$BODY" = ok ]; then ok "[$p] web globals: a clone whose forEach throws leaves no trap"; else bad "[$p] web globals: clone with a throwing forEach: $ST $BODY"; fi
  jp_dep "$p/{id}:webclonekeep" 'var kept; function invoke(i){ Map.prototype.forEach = function (cb) { kept = cb; }; structuredClone(new Map()); kept(kept, kept); return "ok"; }'
  jp_call "$p/30:webclonekeep"
  if [ "$ST" = 200 ] && [ "$BODY" = ok ]; then ok "[$p] web globals: a clone whose forEach keeps the collector leaves no trap"; else bad "[$p] web globals: clone with a kept collector: $ST $BODY"; fi
  jp_dep "$p/{id}:webpollute" 'function invoke(i){ structuredClone(JSON.parse("{\"__proto__\":{\"polluted\":1}}")); new URLSearchParams("__proto__=1&polluted=2"); return ({}).polluted === undefined ? "clean" : "polluted"; }'
  jp_call "$p/30:webpollute"
  if [ "$ST" = 200 ] && [ "$BODY" = clean ]; then ok "[$p] web globals: no prototype pollution"; else bad "[$p] web globals pollution probe: $ST $BODY"; fi
}

jp_cells() {
  local p="$1" a b
  # Control: a verb of the same shape without queued work succeeds and its write lands, so the cells below are about queued
  # promise work and not a broken fixture.
  jp_dep "$p/{id}:sync" 'function invoke(i){ obj.set("ctl", 1); return "done"; }'
  jp_done "[$p] synchronous verb" "$p/1:sync"
  jp_has "[$p] synchronous verb's write lands (the intercept path is live)" "$p/1" '"ctl":1'

  # A queued job runs inside the call and its write lands.
  jp_dep "$p/{id}:then" 'function invoke(i){ Promise.resolve().then(function(){ obj.set("late", 1); }); return "done"; }'
  jp_done "[$p] write inside .then" "$p/2:then"
  jp_has "[$p] the .then write landed" "$p/2" '"late":1'

  jp_dep "$p/{id}:micro" 'function invoke(i){ queueMicrotask(function(){ obj.set("late", 1); }); return "done"; }'
  jp_done "[$p] write inside queueMicrotask" "$p/3:micro"
  jp_has "[$p] the queueMicrotask write landed" "$p/3" '"late":1'

  jp_dep "$p/{id}:async" 'async function invoke(i){ await null; obj.set("late", 1); return "done"; }'
  jp_done "[$p] async invoke with await" "$p/4:async"
  jp_has "[$p] the write after await landed" "$p/4" '"late":1'

  jp_dep "$p/{id}:retp" 'function invoke(i){ return Promise.resolve().then(function(){ return "done"; }); }'
  jp_done "[$p] a returned promise answers its value" "$p/5:retp"

  jp_dep "$p/{id}:fin" 'function invoke(i){ var r = new FinalizationRegistry(function(){ obj.set("late", 1); }); var t = {}; r.register(t, 1); t = null; return "done"; }'
  jp_done "[$p] a FinalizationRegistry target dropped during the call" "$p/8:fin"
  jp_has "[$p] the cleanup callback ran as a job and its write landed" "$p/8" '"late":1'

  # A rejection still unhandled when the queue empties, a job that throws, and a promise the entry returns that never settles fail the call.
  jp_dep "$p/{id}:unh" 'function invoke(i){ Promise.reject(new Error("x")); return "done"; }'
  jp_422 "[$p] an unhandled rejection" "$p/11:unh"
  jp_dep "$p/{id}:jobthrow" 'function invoke(i){ queueMicrotask(function(){ throw new Error("x"); }); return "done"; }'
  jp_422 "[$p] a queueMicrotask callback that throws" "$p/12:jobthrow"
  jp_dep "$p/{id}:never" 'async function invoke(i){ await new Promise(function(){}); return "done"; }'
  jp_422 "[$p] an entry promise that never settles" "$p/13:never"
  jp_dep "$p/{id}:handled" 'function invoke(i){ var q = Promise.reject(new Error("x")); queueMicrotask(function(){ q.catch(function(){}); }); return "done"; }'
  jp_done "[$p] a rejection handled before the queue empties" "$p/14:handled"

  # Work the top level queued runs before the entry, and a rejection it leaves unhandled when that queue empties fails the call
  # even when the entry would have handled it.
  jp_dep "$p/{id}:toplevel" 'queueMicrotask(function(){ globalThis.ready = 1; }); function invoke(i){ if (globalThis.ready !== 1) return "early"; obj.set("tl", 1); return "done"; }'
  jp_done "[$p] top-level work runs before the entry" "$p/17:toplevel"
  jp_has "[$p] the entry saw the top-level job's effect" "$p/17" '"tl":1'
  jp_dep "$p/{id}:toprej" 'Promise.reject(new Error("x")); function invoke(i){ return "done"; }'
  jp_422 "[$p] a top-level rejection left unhandled" "$p/18:toprej"
  jp_dep "$p/{id}:toplate" 'var init = (async function(){ throw new Error("init"); })(); async function invoke(i){ try { await init; } catch (e) { return "caught"; } }'
  jp_422 "[$p] a top-level rejection only the entry handles" "$p/19:toplate"

  # Reading the answer is script too: work its toJSON or getter queues runs before the call answers, with the bytes already read kept.
  jp_dep "$p/{id}:readjob" 'function invoke(i){ return { toJSON: function(){ queueMicrotask(function(){ obj.set("read", 1); }); return "done"; } }; }'
  jp_call "$p/20:readjob"
  if [ "$ST" = 200 ] && [ "$BODY" = '"done"' ]; then ok "[$p] a read that queues a job answers its bytes"; else bad "[$p] read that queues a job: $ST $BODY"; fi
  jp_has "[$p] the job the read queued ran and its write landed" "$p/20" '"read":1'
  jp_dep "$p/{id}:readrej" 'function invoke(i){ return { toJSON: function(){ Promise.reject(new Error("x")); return "done"; } }; }'
  jp_422 "[$p] a read that leaves a rejection unhandled" "$p/21:readrej"
  jp_dep "$p/{id}:readthrow" 'function invoke(i){ return { toJSON: function(){ queueMicrotask(function(){ obj.set("read", 1); }); throw new Error("x"); } }; }'
  jp_422 "[$p] a read that queues a job and then throws" "$p/22:readthrow"
  jp_lacks "[$p] a read that throws runs no job it queued" "$p/22" '"read":1'
  jp_dep "$p/{id}:readhandle" 'function handle(i){ return { status: 200, body: { toJSON: function(){ queueMicrotask(function(){ obj.set("read", 1); }); return "x"; } } }; }' '&http=true'
  jp_call "$p/23:readhandle"
  if [ "$ST" = 200 ] && [ "$BODY" = '"x"' ]; then ok "[$p] an http handle's read that queues a job answers its bytes"; else bad "[$p] http handle read: $ST $BODY"; fi
  jp_has "[$p] the job the http handle's read queued ran" "$p/23" '"read":1'

  # A stop inside a job: the stop's own status, and no write after it.
  jp_dep "$p/{id}:refuse" 'function invoke(i){ Promise.resolve().then(function(){ try { new ArrayBuffer(1073741824); } catch (e) {} obj.set("after", 1); }); return "done"; }'
  jp_status "[$p] a heap refusal inside a .then" "$p/15:refuse" 507 memory-limit
  jp_lacks "[$p] no write after the refusal" "$p/15" after

  # An HTTP verb: a job's write lands, and a failing job's pre-return write follows the thrown-error rule.
  jp_dep "$p/{id}:httpthen" 'async function handle(i){ await null; obj.set("late", 1); return { status: 200, body: "x" }; }' '&http=true'
  jp_call "$p/9:httpthen"
  if [ "$ST" = 200 ] && [ "$BODY" = x ]; then ok "[$p] async http handle answers 200"; else bad "[$p] async http handle: $ST $BODY"; fi
  jp_has "[$p] the http handle's write after await landed" "$p/9" '"late":1'
  jp_dep "$p/{id}:httpthrow" 'function handle(i){ obj.set("pre", 1); throw new Error("boom"); }' '&http=true'
  jp_dep "$p/{id}:httprej" 'function handle(i){ obj.set("pre", 1); Promise.reject(new Error("boom")); return { status: 200, body: "x" }; }' '&http=true'
  jp_status "[$p] http throwing twin" "$p/10:httpthrow" 422 script-error
  jp_422 "[$p] http handle with an unhandled rejection" "$p/16:httprej"
  jp_lacks "[$p] the http throw's pre-return write was discarded" "$p/10" '"pre":1'
  jp_lacks "[$p] the http rejection's pre-return write was discarded" "$p/16" '"pre":1'

  # A write before a failing job follows the rule for a thrown error, whatever it is.
  jp_dep "$p/{id}:rejpre" 'function invoke(i){ obj.set("pre", 1); Promise.resolve().then(function(){ obj.set("late", 1); Promise.reject(new Error("x")); }); return "done"; }'
  jp_dep "$p/{id}:throwpre" 'function invoke(i){ obj.set("pre", 1); throw new Error("boom"); }'
  jp_422 "[$p] write, then a job that leaves a rejection unhandled" "$p/6:rejpre"
  jp_status "[$p] throwing twin" "$p/7:throwpre" 422 script-error
  case "$(jp_obj "$p/6")" in *'"pre":1'*) a=lands ;; *) a=discarded ;; esac
  case "$(jp_obj "$p/7")" in *'"pre":1'*) b=lands ;; *) b=discarded ;; esac
  [ "$a" = "$b" ] && ok "[$p] a pre-failure write is $a for the failing job exactly as for a throw" || bad "[$p] failing job $a but throw $b"
}


# ---- only the host attests host codes ---------------------------------------------------------------
# Reserved codes a verb may not raise. Each is a host-attested status or header source.
RESERVED="unauthorized quota cpu-budget timeout unavailable memory-limit composition-cycle unsupported-feature egress-denied secret-denied object-too-large precondition-failed property-final forbidden-side-effect internal invalid-component payload-too-large invalid-source application-error invalid-verb-response signature-invalid request-in-flight trap"

# call_raise <label> <verb-url> <input> <code>: POST, then assert the answer is the verb's own
# error. The headers land in $HDR and the body in $BODY.
BODY=
call_raise() { # label url input code
  local label="$1" url="$2" input="$3" code="$4" st
  BODY="$(curl -gs -D "$HDR" -X POST -H "$AH" -H 'Content-Type: text/plain' --data-binary "$input" "$url")"
  st="$(awk 'NR==1{print $2}' "$HDR")"
  [ "$st" = 422 ] && ok "$label: $code is answered 422" || bad "$label: $code wanted 422, got '$st' ($BODY)"
  if grep -qi '^www-authenticate:' "$HDR"; then bad "$label: $code carries WWW-Authenticate"; else ok "$label: $code carries no WWW-Authenticate"; fi
  if grep -qi '^retry-after:' "$HDR"; then bad "$label: $code carries Retry-After"; else ok "$label: $code carries no Retry-After"; fi
  case "$BODY" in
    *"\"restact_code\":\"$code\""*) bad "$label: $code is echoed as the answer's restact_code ($BODY)" ;;
    *) ok "$label: $code is not echoed as the answer's restact_code" ;;
  esac
}

att_wasm_cells() {
  local p="$1/wasm" c st
  if [ ! -f "$ATT_PROBE" ]; then bad "[$p] $ATT_PROBE is not built (scripts/build-examples.sh)"; return; fi
  curl -gsf -o /dev/null -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$ATT_PROBE" \
    "$B/act/modules?verb=$p/%7Bid%7D:wrun&kind=action&exec=public&object=allow&$WALL" && ok "[$p] deploy the probe" || { bad "[$p] probe deploy failed"; return; }
  curl -gsf -o /dev/null -H "$AH" -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/$p/o" || bad "[$p] seed object"
  # script-error is a script runner's own report, so only a compiled verb can forge it.
  for c in $RESERVED script-error; do
    call_raise "[$p]" "$B/act/$p/o:wrun" "raise $c forged by the verb" "$c"
    case "$BODY" in
      *'"restact_code":"invalid-input"'*"$c"*|*"$c"*'"restact_code":"invalid-input"'*) ok "[$p] $c: invalid-input, detail names the attempted code" ;;
      *) bad "[$p] $c: wanted restact_code invalid-input with the attempted code in the detail, got $BODY" ;;
    esac
  done
  # Guest-raisable codes and an application code (a name the host does not reserve, such as host-error, is one) keep the verb's own code and status.
  for pair in forbidden:403 not-found:404 conflict:409 invalid-input:422 probe-failed:422 host-error:422; do
    c="${pair%%:*}"; st="${pair##*:}"
    BODY="$(curl -gs -D "$HDR" -X POST -H "$AH" -H 'Content-Type: text/plain' --data-binary "raise $c own" "$B/act/$p/o:wrun")"
    [ "$(awk 'NR==1{print $2}' "$HDR")" = "$st" ] && ok "[$p] $c passes through as $st" || bad "[$p] $c wanted $st, got $(awk 'NR==1{print $2}' "$HDR")"
    case "$BODY" in *"\"restact_code\":\"$c\""*) ok "[$p] $c keeps its restact_code" ;; *) bad "[$p] $c lost its restact_code ($BODY)" ;; esac
  done
}

# A script verb forges the host-error tag (SOH-delimited) with the code it is handed.
JS_FORGE='function invoke(i){ throw new Error("\u0001restact-host-error\u0001" + i + "\u0001forged by the script"); }'
PY_FORGE='def invoke(i):
    raise RuntimeError("\x01restact-host-error\x01" + i + "\x01forged by the script")'
att_runner_cells() { # label js|py
  local p="$1/$2" t="$2" lang runner src req c
  if [ "$t" = js ]; then lang=text/javascript; runner="$JS_RUNNER"; src="$JS_FORGE"; req="${RESTACT_REQUIRE_JS:-0}"
  else lang=text/x-python; runner="$PY_RUNNER"; src="$PY_FORGE"; req="${RESTACT_REQUIRE_PY:-0}"; fi
  if [ ! -f "$runner" ]; then
    if [ "$req" = 1 ]; then bad "[$p] $runner missing but the $t tier is required"; else echo "  (skip) [$p] $t runner not built"; fi
    return
  fi
  c="$(curl -gs -o "$BODYF" -w '%{http_code}' -H "$AH" -X POST -H "Content-Type: $lang" --data-binary "$src" \
    "$B/act/modules?verb=$p:forge&kind=action&lang=$lang&exec=public&$WALL")"
  case "$c" in 20?) ok "[$p] deploy the forging verb" ;; *) bad "[$p] deploy failed: $c $(head -c 300 "$BODYF")"; return ;; esac
  for c in $RESERVED; do
    call_raise "[$p]" "$B/act/$p:forge" "$c" "$c"
    case "$BODY" in
      *'"restact_code":"invalid-input"'*"$c"*|*"$c"*'"restact_code":"invalid-input"'*) ok "[$p] $c: invalid-input, detail names the attempted code" ;;
      *) bad "[$p] $c: wanted restact_code invalid-input with the attempted code in the detail, got $BODY" ;;
    esac
  done
}

# The host's own refusals keep their status and headers.
att_own_refusals() {
  local p="$1" st body
  curl -gs -o /dev/null -D "$HDR" -H 'Authorization: Bearer not.a.token' "$B/act/$p/o"
  st="$(awk 'NR==1{print $2}' "$HDR")"
  [ "$st" = 401 ] && ok "[$p] a bad bearer is still 401" || bad "[$p] a bad bearer wanted 401, got '$st'"
  grep -qi '^www-authenticate: *bearer' "$HDR" && ok "[$p] ...with WWW-Authenticate: Bearer" || bad "[$p] 401 lost WWW-Authenticate"
  # A runner-minted cpu-budget stays attested: 429 and its own code, with no Retry-After, since the same call costs the same again.
  curl -gsf -o /dev/null -H "$AH" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ while(true){} }' \
    "$B/act/modules?verb=$p:spin&kind=action&lang=text/javascript&exec=public&wall_ms=30000" || { bad "[$p] spin deploy failed"; return; }
  body="$(curl -gs -D "$HDR" -H "$AH" -X POST -d x "$B/act/$p:spin")"
  st="$(awk 'NR==1{print $2}' "$HDR")"
  [ "$st" = 429 ] && ok "[$p] a runner-minted cpu-budget is still 429" || bad "[$p] spin wanted 429, got '$st' ($body)"
  case "$body" in *'"restact_code":"cpu-budget"'*) ok "[$p] ...named cpu-budget" ;; *) bad "[$p] spin not named cpu-budget ($body)" ;; esac
  grep -qi '^retry-after:' "$HDR" && bad "[$p] cpu-budget 429 carries Retry-After" || ok "[$p] ...with no Retry-After"
  # The same spin in Python is metered by the host: still 429 cpu-budget with no Retry-After.
  if [ -f "$PY_RUNNER" ]; then
    curl -gsf -o /dev/null -H "$AH" -X POST -H 'Content-Type: text/x-python' --data-binary $'def invoke(i):\n    while True:\n        pass' \
      "$B/act/modules?verb=$p:pyspin&kind=action&lang=text/x-python&exec=public&wall_ms=30000" || { bad "[$p] pyspin deploy failed"; return; }
    body="$(curl -gs -D "$HDR" -H "$AH" -X POST -d x "$B/act/$p:pyspin")"
    st="$(awk 'NR==1{print $2}' "$HDR")"
    [ "$st" = 429 ] && ok "[$p] a Python spin is 429" || bad "[$p] pyspin wanted 429, got '$st' ($body)"
    case "$body" in *'"restact_code":"cpu-budget"'*) ok "[$p] ...named cpu-budget" ;; *) bad "[$p] pyspin not named cpu-budget ($body)" ;; esac
    grep -qi '^retry-after:' "$HDR" && bad "[$p] python cpu-budget 429 carries Retry-After" || ok "[$p] ...with no Retry-After"
  fi
  # A real host refusal a script passes up keeps its code and status: a call the verb never declared
  # is refused not-declared (403) by the host, and the verb lets it propagate.
  for pair in "js:text/javascript:function invoke(i){ return compose('$p:nowhere', 'x'); }" \
              "py:text/x-python:def invoke(i):\n    return compose('$p:nowhere', 'x')"; do
    t="${pair%%:*}"; rest="${pair#*:}"; lang="${rest%%:*}"; src="${rest#*:}"
    [ "$t" = js ] && [ ! -f "$JS_RUNNER" ] && continue
    [ "$t" = py ] && [ ! -f "$PY_RUNNER" ] && continue
    curl -gsf -o /dev/null -H "$AH" -X POST -H "Content-Type: $lang" --data-binary "$(printf '%b' "$src")" \
      "$B/act/modules?verb=$p:undeclared$t&kind=action&lang=$lang&exec=public&$WALL" || { bad "[$p] undeclared $t deploy failed"; continue; }
    body="$(curl -gs -D "$HDR" -H "$AH" -X POST -d x "$B/act/$p:undeclared$t")"
    st="$(awk 'NR==1{print $2}' "$HDR")"
    case "$body" in
      *'"restact_code":"not-declared"'*) [ "$st" = 403 ] && ok "[$p] a passed-up not-declared stays attested ($t)" || bad "[$p] passed-up not-declared wanted 403, got $st ($t)" ;;
      *) bad "[$p] passed-up not-declared lost its code ($t): $body" ;;
    esac
  done
}

# restactd's own environment never reaches a guest: with RESTACT_JS_MAX_TICKS=1 set on the host, a
# script of about 200 interrupt ticks still finishes. The host's environment is read back so
# the cell cannot pass vacuously if the variable stops being passed to the host.
JS_BUSY='function invoke(i){ var s = 0; for (var k = 0; k < 1000000; k++) s += k; return s; }'
att_host_env_cap_cell() {
  local p="$1/envcap" body st
  [ -f "$JS_RUNNER" ] || { [ "${RESTACT_REQUIRE_JS:-0}" = 1 ] && bad "[$p] $JS_RUNNER missing but the js tier is required"; return; }
  if [ ! -r "/proc/$HOST/environ" ]; then
    echo "  note: [$p] /proc/$HOST/environ unreadable here; the host-environment check is skipped"
  elif tr '\0' '\n' <"/proc/$HOST/environ" 2>/dev/null | grep -qx 'RESTACT_JS_MAX_TICKS=1'; then
    ok "[$p] the host runs with RESTACT_JS_MAX_TICKS=1 in its environment"
  else bad "[$p] RESTACT_JS_MAX_TICKS=1 is not in the host's environment"; fi
  curl -gsf -o /dev/null -H "$AH" -X POST -H 'Content-Type: text/javascript' --data-binary "$JS_BUSY" \
    "$B/act/modules?verb=$p:busy&kind=action&lang=text/javascript&exec=public&fuel=100000000000&$WALL" || { bad "[$p] busy deploy failed"; return; }
  body="$(curl -gs -o - -w '\n%{http_code}' -H "$AH" -X POST -d x "$B/act/$p:busy")"
  st="${body##*$'\n'}"; body="${body%$'\n'*}"
  [ "$st" = 200 ] && ok "[$p] a ~200-tick script still answers 200 under the host's tick variable" || bad "[$p] busy wanted 200, got '$st' ($body)"
  case "$body" in *499999500000*) ok "[$p] ...with its value" ;; *) bad "[$p] busy lost its value ($body)" ;; esac
}

# ---- who is shown restact_failure (ADR-0214) -------------------------------------------------------
# fd_answer <route> [curl args...]: status, header fields (less Date) and body of one POST.
fd_answer() { local route="$1"; shift; curl -gs -i -X POST "$@" -H 'Content-Type: text/plain' --data-binary x "$B/act/$route" | tr -d '\r' | grep -vi '^date:'; }
# fd_refused <label> <route> <twin-route> [curl args...]: nothing of the failure, and the answer of a verb that failed with other text.
fd_refused() { local label="$1" a b; a="$(fd_answer "$2" "${@:4}")"; b="$(fd_answer "$3" "${@:4}")"
  case "$a" in *"$FD_MARK"*|*restact_failure*) bad "$label: shows the failure: $a" ;; *'"restact_code":'*) ok "$label: shows nothing of the failure" ;; *) bad "$label: no failure answer: $a" ;; esac
  [ "$a" = "$b" ] && ok "$label: the same bytes for a verb with other text" || bad "$label: answers differ: [$a] [$b]"
}
# fd_member <label> <route> <failed-route> [curl args...]: the member names the failed verb and holds the text.
fd_member() { local label="$1" got; req -X POST "${@:4}" -H 'Content-Type: text/plain' --data-binary x "$B/act/$2"
  got="$(printf '%s' "$BODY" | python3 -c 'import json,sys
m = json.load(sys.stdin).get("restact_failure") or {}
print((m.get("source") or {}).get("name"), m.get("message"))' 2>/dev/null)"
  case "$got" in "$3 "*"$FD_MARK"*) ok "$label: the member names $3 and holds the text" ;; *) bad "$label: wanted the member of $3, got $ST $BODY" ;; esac
  case "$(tr -d '\r' <"$HDR" | grep -i '^cache-control:')" in *no-store*) ok "$label: the answer is not stored" ;; *) bad "$label: no Cache-Control: no-store" ;; esac
}
FD_MARK=fd-matrix-runtime-text
# fd_start <route> [curl args...]: run it respond-async and wait; OP = the operation's name.
OP=
fd_start() { local route="$1" i; shift
  req -X POST "$@" -H 'Prefer: respond-async' -H 'Content-Type: text/plain' --data-binary x "$B/act/$route"
  OP="$(printf '%s' "$BODY" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("name") or "")' 2>/dev/null)"
  [ "$ST" = 202 ] && [ -n "$OP" ] || { bad "respond-async $route wanted 202, got $ST $BODY"; return 1; }
  for i in $(seq 1 200); do
    req "$@" "$B/$OP"
    case "$BODY" in *'"done":true'*) return 0 ;; esac
    sleep 0.05
  done
  bad "$OP never settled: $ST $BODY"; return 1
}
# fd_entry <name>: the entry of that operation in the listing on stdin.
fd_entry() { python3 -c 'import json,sys
for o in json.load(sys.stdin).get("operations", []):
    if o["name"] == sys.argv[1]: print(json.dumps(o))' "$1" 2>/dev/null; }
# fd_op_member <label> <route> <failed-route> [curl args...]: the poll and the listing carry the member.
fd_op_member() { local label="$1" route="$2" failed="$3" got how; shift 3
  fd_start "$route" "$@" || return
  for how in poll list; do
    if [ "$how" = poll ]; then req "$@" "$B/$OP"; got="$BODY"; else req "$@" "$B/operations"; got="$(printf '%s' "$BODY" | fd_entry "$OP")"; fi
    case "$(printf '%s' "$got" | python3 -c 'import json,sys
m = json.load(sys.stdin)["error"].get("restact_failure") or {}
print((m.get("source") or {}).get("name"), m.get("message"))' 2>/dev/null)" in
      "$failed "*"$FD_MARK"*) ok "$label ($how): the member names $failed and holds the text" ;; *) bad "$label ($how): wanted the member of $failed, got $ST $got" ;; esac
    case "$(tr -d '\r' <"$HDR" | grep -i '^cache-control:')" in *no-store*) ok "$label ($how): the answer is not stored" ;; *) bad "$label ($how): no Cache-Control: no-store" ;; esac
  done
}
# fd_op_refused <label> <route> <twin-route> [curl args...]: the operation reads nothing of the failure.
fd_op_refused() { local label="$1" one="$2" two="$3" a b listed; shift 3
  fd_start "$one" "$@" || return
  a="${BODY//"$OP"/OP}"
  req "$@" "$B/operations"; listed="$(printf '%s' "$BODY" | fd_entry "$OP")"
  case "$a$listed" in *"$FD_MARK"*|*restact_failure*) bad "$label: shows the failure: $a $listed" ;; *'"restact_code":'*'"restact_code":'*) ok "$label: poll and list show nothing of the failure" ;; *) bad "$label: no failure in the operation: $a $listed" ;; esac
  fd_start "$two" "$@" || return
  b="${BODY//"$OP"/OP}"
  [ "$a" = "$b" ] && ok "$label: the same poll for a verb with other text" || bad "$label: polls differ: [$a] [$b]"
}
# fd_mcp <auth-header> <tool> <args-json>: one tools/call; an empty header is an anonymous caller.
fd_mcp() { local extra=(); [ -n "$1" ] && extra=(-H "$1")
  req "${extra[@]}" -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' \
    -X POST -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"$2\",\"arguments\":$3}}" "$B/mcp"; }
# fd_mcp_member <label> <auth-header> <tool> <args-json> <failed-route>: the problem holds the member, and the text repeats it.
fd_mcp_member() { local got
  fd_mcp "$2" "$3" "$4"
  got="$(printf '%s' "$BODY" | python3 -c 'import json,sys
r = json.load(sys.stdin)["result"]
s = r["structuredContent"]
m = (s.get("error") or s).get("restact_failure") or {}
print((m.get("source") or {}).get("name"), json.loads(r["content"][0]["text"]) == s, m.get("message"))' 2>/dev/null)"
  case "$got" in "$5 True "*"$FD_MARK"*) ok "$1: the member names $5, in both forms" ;; *) bad "$1: wanted the member of $5, got $ST $BODY" ;; esac
}
# fd_mcp_refused <label> <auth-header> <tool> <args-json>: the failure is reported and nothing of it shown.
fd_mcp_refused() { fd_mcp "$2" "$3" "$4"
  case "$BODY" in *"$FD_MARK"*|*restact_failure*) bad "$1: shows the failure: $BODY" ;; *'"restact_code":'*) ok "$1: shows nothing of the failure" ;; *) bad "$1: no failure answer: $ST $BODY" ;; esac
}
# fd_no_store <label>: the answer in $HDR carries exactly one Cache-Control, `no-store`.
fd_no_store() { local got; got="$(tr -d '\r' <"$HDR" | grep -i '^cache-control:' | cut -d' ' -f2-)"
  [ "$got" = no-store ] && ok "$1: Cache-Control is no-store" || bad "$1: wanted Cache-Control no-store, got '$got'"
}
fd_throw() { printf 'function invoke(i){ throw new Error("%s"); }' "$1"; }
fd_matrix() {
  local p="fd$1" x
  if [ ! -f "$JS_RUNNER" ]; then [ "${RESTACT_REQUIRE_JS:-0}" = 1 ] && bad "[$p] $JS_RUNNER missing but the js tier is required"; return; fi
  command -v python3 >/dev/null 2>&1 || { echo "  (skip) [$p] needs python3"; return; }
  say "[$p] who is shown a failed verb's message"
  for x in a b; do
    local text="$FD_MARK"; [ "$x" = b ] && text="$FD_MARK-and-other-text"
    dep js "$AH" "$p-$x:run" action "$(fd_throw "$text")"
    dep js "$BH" "$p-c$x:run" action "$(fd_throw "$text")"
    dep js "$AH" "$p-r$x:run" action "function invoke(i){ return compose(\"$p-c$x:run\"); }" "&calls=$p-c$x:run"
    put_obj "$AH" "$p-o$x" "{\"secret\":\"$text\"}"
    dep js "$AH" "$p-o$x:peek" action 'function invoke(i){ throw new Error(obj.get("secret")); }'
    req -H "$AH" -X PUT -H "$JA" -d '{"write":["owner","sub:bob"],"execute":["public"]}' "$B/act/$p-o$x:peek/policy"; want_2xx "[$p] bob may write $p-o$x:peek"
    dep js "$AH" "$p-l$x:run" action "function invoke(i){ return compose(\"$p-o$x:peek\"); }" "&runs_as=owner&calls=$p-o$x:peek"
  done
  fd_refused "[$p] bob on alice's verb" "$p-a:run" "$p-b:run" -H "$BH"
  fd_refused "[$p] anonymous on alice's verb" "$p-a:run" "$p-b:run"
  fd_member  "[$p] alice on her verb" "$p-a:run" "$p-a:run" -H "$AH"
  # The verb that failed decides, not the one the request named.
  fd_refused "[$p] alice, whose verb composes bob's" "$p-ra:run" "$p-rb:run" -H "$AH"
  fd_refused "[$p] anonymous on the composing verb" "$p-ra:run" "$p-rb:run"
  fd_member  "[$p] bob, who owns the callee" "$p-ra:run" "$p-ca:run" -H "$BH"
  # On lent authority the callee read alice's private value, so bob's write grant on it is not enough.
  fd_refused "[$p] bob, a writer of a callee run on lent authority" "$p-la:run" "$p-lb:run" -H "$BH"
  fd_member  "[$p] alice, who owns the lent callee" "$p-la:run" "$p-oa:peek" -H "$AH"

  # An operation keeps the failure and tests whoever reads it.
  fd_op_member  "[$p] async, alice on her verb" "$p-a:run" "$p-a:run" -H "$AH"
  fd_op_refused "[$p] async, bob on alice's verb" "$p-a:run" "$p-b:run" -H "$BH"
  fd_op_refused "[$p] async, alice whose verb composes bob's" "$p-ra:run" "$p-rb:run" -H "$AH"
  fd_op_member  "[$p] async, bob who owns the callee" "$p-ra:run" "$p-ca:run" -H "$BH"
  fd_op_refused "[$p] async, bob on lent authority" "$p-la:run" "$p-lb:run" -H "$BH"
  fd_op_member  "[$p] async, alice who owns the lent callee" "$p-la:run" "$p-oa:peek" -H "$AH"
  # The /mcp endpoint answers the same callers the same way.
  fd_mcp_member  "[$p] mcp, alice on her verb" "$AH" call_action "{\"route\":\"$p-a:run\"}" "$p-a:run"
  fd_no_store    "[$p] mcp, alice on her verb"
  fd_mcp_member  "[$p] mcp, bob who owns the callee" "$BH" call_action "{\"route\":\"$p-ra:run\"}" "$p-ca:run"
  fd_mcp_refused "[$p] mcp, bob on alice's verb" "$BH" call_action "{\"route\":\"$p-a:run\"}"
  fd_mcp_refused "[$p] mcp, anonymous on alice's verb" "" call_action "{\"route\":\"$p-a:run\"}"
  fd_mcp_refused "[$p] mcp, alice whose verb composes bob's" "$AH" call_action "{\"route\":\"$p-ra:run\"}"
  fd_mcp_refused "[$p] mcp, bob on lent authority" "$BH" call_action "{\"route\":\"$p-la:run\"}"
  if fd_start "$p-a:run" -H "$AH"; then
    fd_mcp_member "[$p] mcp get_operation, alice on her verb" "$AH" get_operation "{\"name\":\"$OP\"}" "$p-a:run"
  fi
  if fd_start "$p-ra:run" -H "$AH"; then
    fd_mcp_refused "[$p] mcp get_operation, alice whose verb composes bob's" "$AH" get_operation "{\"name\":\"$OP\"}"
  fi
  grep -aq 'response message' "$LOG" && ok "[$p] mcp, control: the library's verbose lines are on" || bad "[$p] mcp, the log shows no library line, so it proves nothing"
  grep -aqF "$FD_MARK" "$LOG" && bad "[$p] mcp, the runtime's text is in the host log" || ok "[$p] mcp, the runtime's text is not in the host log"
  # Replaced code: the operation that was described no longer is.
  if fd_start "$p-a:run" -H "$AH"; then
    case "$BODY" in *restact_failure*) ok "[$p] async, described before the code is replaced" ;; *) bad "[$p] async, wanted the member before the replacement: $BODY" ;; esac
    req -H "$AH" -X PUT -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return 1; }' "$B/act/$p-a:run/code"; want_2xx "[$p] alice replaces $p-a:run"
    req -H "$AH" "$B/$OP"
    case "$ST:$BODY" in 200:*"$FD_MARK"*|200:*restact_failure*) bad "[$p] async, replaced code is described: $BODY" ;; 200:*'"restact_code":'*) ok "[$p] async, replaced code is not described" ;; *) bad "[$p] async, poll after the replacement: $ST $BODY" ;; esac
  fi
}


att_matrix() {
  fd_matrix "$1"
  att_wasm_cells "$1"; att_runner_cells "$1" js; att_runner_cells "$1" py
  att_own_refusals "$1/wasm"
  att_host_env_cap_cell "$1"
}


# ---- invocation write scope -------------------------------------------------------------------------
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
get_has()  { local b; b="$(curl -gs -H "$2" "$B/act/$3")"; case "$b" in *"$4"*) ok "$1" ;; *) bad "$1: GET $3 lacks $4: $b" ;; esac; }
get_lacks() { local b; b="$(curl -gs -H "$2" "$B/act/$3")"; case "$b" in *"$4"*) bad "$1: GET $3 holds $4: $b" ;; *) ok "$1" ;; esac; }
get_404()  { local c; c="$(curl -gs -o /dev/null -w '%{http_code}' -H "$2" "$B/act/$3")"; [ "$c" = 404 ] && ok "$1" || bad "$1: GET $3 wanted 404, got $c"; }
put_obj()  { local c; c="$(curl -gs -o /dev/null -w '%{http_code}' -H "$1" -X PUT -H "$JA" -d "$3" "$B/act/$2")"; case "$c" in 20?) : ;; *) bad "seed $2 -> $c" ;; esac; }
# dep <wasm|js> <auth-header> <verb> <kind> <file-or-source> [extra query]
dep() {
  local t="$1" ah="$2" verb="$3" kind="$4" src="$5" extra="${6:-}" c
  if [ "$t" = wasm ]; then
    c="$(curl -gs -o /dev/null -w '%{http_code}' -H "$ah" -X POST -H 'Content-Type: application/wasm' --data-binary @"$src" "$B/act/modules?verb=$verb&kind=$kind&exec=public&object=allow&$WALL$extra")"
  else
    c="$(curl -gs -o /dev/null -w '%{http_code}' -H "$ah" -X POST -H 'Content-Type: text/javascript' --data-binary "$src" "$B/act/modules?verb=$verb&kind=$kind&lang=text/javascript&exec=public&object=allow&$WALL$extra")"
  fi
  case "$c" in 20?) : ;; *) bad "deploy $verb ($t $kind) -> $c" ;; esac
}
# act <auth-header> <route> <input> [scope-value]: POST text; the scope header is sent only when a fourth word is given.
act() { local ah="$1" route="$2" input="$3"; shift 3
  if [ $# -gt 0 ]; then req -H "$ah" -H "$FIELD: $1" -X POST -H 'Content-Type: text/plain' --data-binary "$input" "$B/act/$route"
  else req -H "$ah" -X POST -H 'Content-Type: text/plain' --data-binary "$input" "$B/act/$route"; fi; }

ws_fixtures_ok() {
  local f miss=
  for f in "$PROBE" "$PROBE_EVENT" "$BYTES"; do [ -f "$f" ] || miss="$miss $f"; done
  [ -z "$miss" ] || { bad "fixtures are not built:$miss (scripts/build-examples.sh)"; return 1; }
}

# The direct cells, on whichever backend and consistency level the host was started with.
ws_matrix() {
  local p="$1" P="ws$1"
  say "[$p] the six two-user rows"
  dep wasm "$BH" "$P-row:act" action "$PROBE"
  put_obj "$AH" "$P/a-own" '{"k":"orig"}'
  put_obj "$BH" "$P/b-default" '{"k":"orig"}'
  put_obj "$BH" "$P/b-read" '{"k":"orig","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}'
  put_obj "$BH" "$P/b-private" '{"k":"orig","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}'
  put_obj "$BH" "$P/b-open" '{"k":"orig","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}'
  # Control (no scope): the baseline each row differs from, so a refusal is the scope's and not the host's own.
  act "$AH" "$P-row:act" "setat $P/a-own ctl 1";        want_2xx "[$p] baseline: the caller's own object"
  act "$AH" "$P-row:act" "setat $P/b-default k x";      want_status "[$p] baseline: another's object with no \$policy is private" 404
  act "$AH" "$P-row:act" "setat $P/b-read k x";         want_status "[$p] baseline: another's public-read object" 403
  act "$AH" "$P-row:act" "setat $P/b-private k x";      want_status "[$p] baseline: another's private object" 404
  act "$AH" "$P-row:act" "setat $P/b-open ctl 1";       want_2xx "[$p] baseline: another's public-write object"
  act "$AH" "$P-row:act" "setat $P/a-own \$policy x";   want_status "[$p] baseline: a \$policy member" 403
  act "$AH" "$P-row:act" "setat $P/baseline-new k 1";   want_2xx "[$p] baseline: a path nobody wrote"
  local S='"elsewhere/x"'
  act "$AH" "$P-row:act" "setat $P/a-own k changed" "$S";      want_forbidden "[$p] scoped: the caller's own object"
  act "$AH" "$P-row:act" "setat $P/b-default k changed" "$S";  want_forbidden "[$p] scoped: another's object with no \$policy"
  act "$AH" "$P-row:act" "setat $P/b-read k changed" "$S";     want_forbidden "[$p] scoped: another's public-read object"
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
  for v in '"a" "b"' 'bare' 'none, "a"' '"a";x=1' 'none;x=1' '("a" "b")' '"//leading"' "\"$P/a-own:act\"" "\"$P/{id}\"" "\"$P/../x\"" '""'; do
    act "$AH" "$P-row:act" "setat $P/never-400 k 1" "$v"; want_400 "[$p] value [$v]"
  done
  req -H "$AH" -H "$FIELD;" -X POST -H 'Content-Type: text/plain' --data-binary "setat $P/never-400 k 1" "$B/act/$P-row:act"; want_400 "[$p] an empty value"
  get_404 "[$p] ...no malformed value wrote anything" "$AH" "$P/never-400"
  local many; many="$(for i in $(seq 1 17); do printf '"%s/m%s", ' "$P" "$i"; done)"; many="${many%, }"
  act "$AH" "$P-row:act" "setat $P/never-400 k 1" "$many"; want_400 "[$p] 17 members"
  local ok16; ok16="$(for i in $(seq 1 15); do printf '"%s/m%s", ' "$P" "$i"; done)\"$P/never-400\""
  act "$AH" "$P-row:act" "setat $P/never-400 k 1" "$ok16"; want_2xx "[$p] 16 members are accepted"
  req -H "$AH" -H "$FIELD: \"$P\"" "$B/act/$P-row:act/props"; want_400 "[$p] the field on a verb-property route"
  req -H "$AH" -H "$FIELD: \"$P\"" "$B/act/$P-row:act/policy"; want_400 "[$p] the field on the policy route"

  say "[$p] the echo, Vary, and a function"
  S="\"$P/a-own\", \"$P/b-open\""
  act "$AH" "$P-row:act" "getat $P/a-own k" "$S"
  [ "$(echo_of | tr -d ' ')" = "$(printf '%s' "$S" | tr -d ' ')" ] && ok "[$p] a verb answer echoes the scope" || bad "[$p] a verb answer echoed '$(echo_of)'"
  act "$AH" "$P-row:act" "getat $P/a-own k"
  hdr_has "$FIELD" && bad "[$p] an unscoped answer carries $FIELD" || ok "[$p] an unscoped answer carries no $FIELD"
  req -H "$AH" -H "$FIELD: $S" "$B/act/$P/a-own"
  [ "$(echo_of | tr -d ' ')" = "$(printf '%s' "$S" | tr -d ' ')" ] && ok "[$p] an object GET echoes the scope" || bad "[$p] an object GET echoed '$(echo_of)'"
  tr -d '\r' <"$HDR" | grep -i '^vary:' | grep -qi "$FIELD" && ok "[$p] ...and varies on it" || bad "[$p] a cacheable GET that carries $FIELD lacks Vary: $FIELD"
  req -H "$AH" -H "$FIELD: \"$P/zzz\"" "$B/act/$P/never-there"
  [ "$ST" = 404 ] && [ -n "$(echo_of)" ] && ok "[$p] a 404 to a scoped request carries the field" || bad "[$p] 404 scoped: status $ST echo '$(echo_of)'"
  dep wasm "$BH" "$P-fn:fn" function "$PROBE"
  req -H "$AH" -H "$FIELD: $S" "$B/act/$P-fn:fn?input=anon"
  [ "$ST" = 200 ] && [ -n "$(echo_of)" ] && ok "[$p] a function accepts the field and echoes it" || bad "[$p] function: status $ST echo '$(echo_of)'"

  say "[$p] the request's own write"
  put_obj "$AH" "$P/own-put" '{"k":"orig"}'
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -X PUT -H "$JA" -d '{"k":"new"}' "$B/act/$P/own-put";  want_forbidden "[$p] a PUT outside the scope"
  get_has "[$p] ...the object is unchanged" "$AH" "$P/own-put" '"k":"orig"'
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -X PUT -H "$JA" -d '{"k":"1"}' "$B/act/$P/own-put-new";  want_forbidden "[$p] a creating PUT outside the scope"
  get_404 "[$p] ...nothing was created" "$AH" "$P/own-put-new"
  req -H "$AH" -H "$FIELD: \"$P/own-put\"" -X PUT -H "$JA" -d '{"k":"new"}' "$B/act/$P/own-put";  want_2xx "[$p] a PUT inside the scope"
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -X DELETE "$B/act/$P/own-put";  want_forbidden "[$p] a DELETE outside the scope"
  get_has "[$p] ...the object survives" "$AH" "$P/own-put" '"k":"new"'
  req -H "$AH" -H "$FIELD: \"$P/own-put\"" -X DELETE "$B/act/$P/own-put";  want_2xx "[$p] a DELETE inside the scope"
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
ws_conformance_group() {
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
ws_extras() {
  local p="$1" P="ws$1x" loc S
  dep wasm "$BH" "$P-x:act" action "$PROBE"
  put_obj "$AH" "$P/async-t" '{"seed":"1"}'
  put_obj "$AH" "$P/async-ok" '{"seed":"1"}'

  say "[$p] an asynchronous operation keeps its scope"
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -H 'Prefer: respond-async' -X POST --data-binary "setat $P/async-t k v" "$B/act/$P-x:act"
  if [ "$ST" = 202 ]; then
    ok "[$p] a scoped respond-async start is 202"
    [ -n "$(echo_of)" ] && ok "[$p] ...and the 202 carries the field" || bad "[$p] the 202 carries no $FIELD"
    loc="$(tr -d '\r' <"$HDR" | grep -i '^location:' | sed -E 's/^[^:]*: *//')"
    if await_op "$loc"; then
      case "$BODY" in *forbidden*) ok "[$p] the operation ended refused: forbidden" ;; *) bad "[$p] the operation did not end forbidden: $BODY" ;; esac
    else bad "[$p] the operation did not finish: $BODY"; fi
    get_lacks "[$p] ...and its write never landed" "$AH" "$P/async-t" '"k":"v"'
  else bad "[$p] a scoped respond-async start: wanted 202, got $ST $BODY"; fi
  req -H "$AH" -H "$FIELD: \"$P/async-ok\"" -H 'Prefer: respond-async' -X POST --data-binary "setat $P/async-ok k v" "$B/act/$P-x:act"
  loc="$(tr -d '\r' <"$HDR" | grep -i '^location:' | sed -E 's/^[^:]*: *//')"
  if [ -n "$loc" ] && await_op "$loc"; then get_has "[$p] an operation writes inside its scope" "$AH" "$P/async-ok" '"k":"v"'; else bad "[$p] the in-scope operation did not run: $ST $BODY"; fi

  say "[$p] an Idempotency-Key replay carries the original's scope"
  S="\"$P/idem-t\""
  req -H "$AH" -H "$FIELD: $S" -H 'Idempotency-Key: ws-idem-1' -X POST --data-binary "setat $P/idem-t k 1" "$B/act/$P-x:act"
  want_2xx "[$p] the keyed call"
  [ "$(echo_of)" = "$S" ] && ok "[$p] ...echoes its scope" || bad "[$p] the keyed call echoed '$(echo_of)'"
  req -H "$AH" -H 'Idempotency-Key: ws-idem-1' -X POST --data-binary "setat $P/idem-t k 1" "$B/act/$P-x:act"
  want_2xx "[$p] the replay"
  [ "$(echo_of)" = "$S" ] && ok "[$p] ...carries the scope the original ran under" || bad "[$p] the replay echoed '$(echo_of)' (wanted $S)"
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -H 'Idempotency-Key: ws-idem-1' -X POST --data-binary "setat $P/idem-t k 1" "$B/act/$P-x:act"
  want_2xx "[$p] the replay under a different scope"
  [ "$(echo_of)" = "$S" ] && ok "[$p] ...still carries the original's scope" || bad "[$p] the replay under another scope echoed '$(echo_of)' (wanted $S)"
  req -H "$AH" -H 'Idempotency-Key: ws-idem-2' -X POST --data-binary "setat $P/idem-u k 1" "$B/act/$P-x:act"
  want_2xx "[$p] an unscoped keyed call"
  [ -z "$(echo_of)" ] && ok "[$p] ...echoes no scope" || bad "[$p] the unscoped keyed call echoed '$(echo_of)'"
  req -H "$AH" -H "$FIELD: \"elsewhere/x\"" -H 'Idempotency-Key: ws-idem-2' -X POST --data-binary "setat $P/idem-u k 1" "$B/act/$P-x:act"
  want_2xx "[$p] the unscoped original's replay sent with a scope"
  [ -z "$(echo_of)" ] && ok "[$p] ...carries no scope field" || bad "[$p] an unscoped original's replay echoed '$(echo_of)'"

  say "[$p] /mcp: call_action reads the field, another tool refuses it"
  put_obj "$AH" "$P/mcp-t" '{"seed":"1"}'
  # The facet hands a verb its JSON input as text, so the verb here reads the target path from an object.
  dep js "$BH" "$P-mcp:act" action 'function invoke(i){ var o = JSON.parse(i); obj.setAt(o.path, "k", "v"); return "ok"; }'
  mcp call_action "{\"route\":\"$P-mcp:act\",\"input\":{\"path\":\"$P/mcp-t\"}}" '"elsewhere/x"'
  case "$BODY" in *'"isError":true'*403*|*403*'"isError":true'*) ok "[$p] call_action under a scope that excludes the target is a tool error carrying 403" ;; *) bad "[$p] call_action scoped: $BODY" ;; esac
  [ -n "$(echo_of)" ] && ok "[$p] ...and the HTTP response carries the field" || bad "[$p] the /mcp response carries no $FIELD"
  get_lacks "[$p] ...the write did not land" "$AH" "$P/mcp-t" '"k":"v"'
  mcp call_action "{\"route\":\"$P-mcp:act\",\"input\":{\"path\":\"$P/mcp-t\"}}" "\"$P/mcp-t\""
  case "$BODY" in *'"isError":false'*) ok "[$p] call_action inside the scope runs" ;; *) bad "[$p] call_action inside the scope: $BODY" ;; esac
  get_has "[$p] ...and its write landed" "$AH" "$P/mcp-t" '"k":"v"'
  mcp list_verbs '{}' '"elsewhere/x"'
  case "$BODY" in *'"isError":true'*400*|*400*'"isError":true'*) ok "[$p] another tool with the field is a tool error carrying a 400" ;; *) bad "[$p] list_verbs with the field: $BODY" ;; esac
  mcp list_verbs '{}'
  case "$BODY" in *'"isError":true'*) bad "[$p] list_verbs without the field is a tool error: $BODY" ;; *) ok "[$p] control: the same tool without the field works" ;; esac
}

# A typed connector call is refused unless the connector's stored owner is the scoping caller, before anything is sent.
# The origin counts requests, so a refusal that still sent would show. Needs python3 and the JS runner.
ws_connector_cells() {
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
' "$origin_log" "$port" >/dev/null 2>&1 &
  ORIGIN_PID=$!
  sleep 0.5
  start_ws RESTACT_EGRESS_ALLOW="localhost:$port" RESTACT_EGRESS_ALLOW_LOOPBACK=1 RESTACT_EGRESS_CONNECTOR_PREFIX='ws/{ws}/connectors' \
    RESTACT_SECRETS_URL="file:$sec/secrets.json" || { kill "$ORIGIN_PID" 2>/dev/null; ORIGIN_PID=; rm -rf "$sec"; return; }
  local who ah n
  for who in alice:1 bob:2; do
    ah="Authorization: Bearer $(mint "${who%%:*}")"; n="${who##*:}"
    put_obj "$ah" "ws/$n/budget/state" '{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]},"totals":"{\"periodStart\":\"0\",\"nextLedgerSeq\":\"1\"}"}'
    # Both connectors use alice's one secret: a secret another owner cannot read would refuse the call before the scope gate is reached.
    if [ "$n" = 1 ]; then
      req -H "$ah" -X PUT -H "$JA" -d '{"value":"sk-test-0123456789-abcdef","connectors":["ws/1/connectors/llm","ws/2/connectors/llm"]}' "$B/secrets/ws/1/key"
      [ "$ST" = 201 ] || bad "[$p] setup: PUT /secrets/ws/1/key: $ST"
    fi
    req -H "$ah" -X PUT -H "$JA" -d "{\"\$policy\":{\"read\":[\"public\"],\"write\":[\"owner\"],\"delete\":[\"owner\"]},\"kind\":\"llm\",\"provider\":\"anthropic-messages/v1\",\"destination\":\"{\\\"host\\\":\\\"localhost\\\",\\\"port\\\":\\\"$port\\\",\\\"tls\\\":\\\"required\\\"}\",\"secretRefs\":\"[\\\"ws/1/key\\\"]\",\"models\":\"{\\\"default\\\":\\\"m\\\",\\\"allowed\\\":[\\\"m\\\"]}\",\"budget\":\"ws/$n/budget\"}" "$B/act/ws/$n/connectors/llm"
    case "$ST" in 20?) ok "[$p] the connector ws/$n/connectors/llm exists" ;; *) bad "[$p] connector ws/$n/connectors/llm: $ST $BODY" ;; esac
  done
  dep js "$BH" "$P-llm:act" action 'function invoke(i){ var r = llm.complete({connector: i, messages: [{role: "user", content: "hi"}]}); return String(r.text); }' '&llm=allow'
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


# ---- policy write over a call edge that has become invalid -----------------------------------------
# The write re-validates the stored code, so a callee since redeployed as an action refuses it as a deploy would.
pg_dep() { # route kind query source
  curl -gs -w '\n%{http_code}' -X POST -H "$JSCT" --data-binary "$4" "$B/act/modules?verb=$1&kind=$2&lang=text/javascript&exec=public&$WALL$3"
}
policy_graph_cells() { # <label> [KEY=VAL...]
  local p="$1"; shift
  [ "$HAVE_JS" = 1 ] || { echo "  (skip) [$p] the policy-write cells need the JS runner"; return 0; }
  say "[$p] a policy write over a call edge that became invalid"
  boot RESTACT_VERB_HTTP_HANDLERS=1 "$@" || return 1
  local shape kind q src method n got detail t="pg$p$$" fn='function invoke(i){ return "answer"; }'
  for shape in function:function http-action:action http-function:function; do
    n="$t${shape%%:*}"; n="${n//-/}"; kind="${shape#*:}"; q=; src="$fn"; method=GET
    case "$shape" in http-*) q='&http=true'; src='function handle(i){ return {status: 200, body: "answer"}; }';; esac
    [ "$kind" = action ] && method=POST
    got="$(pg_dep "$n:callee" function '' "$fn")"; want "[$p] $shape: deploy the callee" 201 "${got##*$'\n'}"
    got="$(pg_dep "$n:caller" "$kind" "$q&calls=$n:callee" "$src")"; want "[$p] $shape: deploy the caller" 201 "${got##*$'\n'}"
    code "[$p] $shape: the policy write over a sound edge" 204 -X PUT -H "$JA" -d '{"execute":["public"]}' "$B/act/$n:caller/policy"
    got="$(pg_dep "$n:callee" action '' "$fn")"; want "[$p] $shape: the callee becomes an action" 201 "${got##*$'\n'}"
    got="$(pg_dep "$n:other" "$kind" "$q&calls=$n:callee" "$src")"; want "[$p] $shape: a deploy with that edge is 400" 400 "${got##*$'\n'}"
    detail="$(printf '%s' "${got%$'\n'*}" | sed -n 's/.*"detail":"\([^"]*\)".*/\1/p')"
    [ -n "$detail" ] && ok "[$p] $shape: the deploy names a detail" || bad "[$p] $shape: no detail in $got"
    req -X PUT -H "$JA" -d '{"execute":["sub:carol"]}' "$B/act/$n:caller/policy"
    want_status "[$p] $shape: the policy write is refused as that deploy is" 400
    want "[$p] $shape: the code is invalid-call-graph" '"restact_code":"invalid-call-graph"' "$BODY"
    want "[$p] $shape: the detail is the deploy's" "\"detail\":\"${detail:-no-detail}\"" "$BODY"
    want "[$p] $shape: the detail names the callee" "$n:callee" "$BODY"
    hdr_has retry-after && bad "[$p] $shape: a retry cannot succeed, yet Retry-After was sent" || ok "[$p] $shape: no Retry-After"
    nbody "[$p] $shape: the stored policy is unchanged" carol "$B/act/$n:caller/policy"
    body "[$p] $shape: the verb still answers" answer -X "$method" "$B/act/$n:caller"
    got="$(pg_dep "$n:callee" function '' "$fn")"; want "[$p] $shape: the callee is a function again" 201 "${got##*$'\n'}"
    code "[$p] $shape: the same write succeeds" 204 -X PUT -H "$JA" -d '{"execute":["public"]}' "$B/act/$n:caller/policy"
  done
  stop_host
}

# ---- real quota 429 keeps Retry-After --------------------------------------------------------------
quota_429() { # <label> [KEY=VAL...]
  local iso="$1"; shift
  say "Quota 429 keeps Retry-After ($iso)"
  boot RESTACT_QUOTA_CALLS=3 RESTACT_QUOTA_WINDOW_SECS=60 "$@" || return 1
  [ -f "$DEMO" ] || { bad "[$iso] $DEMO is not built (scripts/build-examples.sh)"; return 1; }
  code "[$iso] deploy demo:run" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=demo:run&kind=action&exec=public&$WALL"
  local n
  for n in 1 2 3; do curl -gs -o /dev/null -X POST --data-binary "echo $n" "$B/act/demo:run"; done
  curl -gs -o /dev/null -D "$HDR" -X POST --data-binary 'echo 4' "$B/act/demo:run"
  [ "$(awk 'NR==1{print $2}' "$HDR")" = 429 ] && ok "[$iso] over-quota call is 429" || bad "[$iso] over-quota call wanted 429 ($(head -1 "$HDR"))"
  grep -qi '^retry-after:' "$HDR" && ok "[$iso] ...with Retry-After" || bad "[$iso] 429 lost Retry-After"
}

# ---- a fenced deployment record under process isolation ---------------------------------------------
# A record whose code blob is gone or unreadable keeps applying its declared data properties and answers 503
# unavailable with no Retry-After; every worker restores the registry from the store on every request. The
# in-process cells are host/src/tests/fenced_record_tests.rs.
SECRET_VAL=S3CRET-1769
fr_start() { boot_same RESTACT_JWT_SECRET="$SECRET" RESTACT_IDENTITY_DISCLOSE_REAL=1 RESTACT_ISOLATION=process; }
# body <args...> : the response body. st <args...> : the status. ra <args...> : the Retry-After header or "-".
fr_body() { curl -gs "$@"; }
fr_st()   { curl -gs -o /dev/null -w '%{http_code}' "$@"; }
fr_ra()   { local h; h="$(curl -gs -o /dev/null -D - "$@" | tr -d '\r' | awk -F': ' 'tolower($1)=="retry-after"{print $2}')"; printf '%s' "${h:--}"; }

fr_eq()   { local d="$1" w="$2" g="$3"; [ "$g" = "$w" ] && ok "$d" || bad "$d: wanted '$w', got '$g'"; }
fr_lacks(){ local d="$1" n="$2" g="$3"; case "$g" in *"$n"*) bad "$d: '$n' present in '$g'";; *) ok "$d";; esac; }
fr_has()  { local d="$1" n="$2" g="$3"; case "$g" in *"$n"*) ok "$d";; *) bad "$d: wanted *$n*, got '$g'";; esac; }

fr_probe() { fr_body "${FBOB[@]}" -X POST --data "$1" "$B/act/bp/1:probe"; }

# readers <label> : every reader of the declaration as bob / anonymous, none may show the value.
fr_readers() {
  local l="$1"
  fr_eq    "$l: bob get-at of the owner-only property" "<none>" "$(fr_probe 'getat vault/1 secret')"
  fr_eq    "$l: bob's bound get" "<none>" "$(fr_body "${FBOB[@]}" -X POST --data 'get secret' "$B/act/vault/1:peek")"
  fr_lacks "$l: obj.query does not project it" "$SECRET_VAL" "$(fr_probe 'qry vault/ secret 0 10')"
  fr_lacks "$l: shape-at does not name it" "secret" "$(fr_probe 'shapeat vault/1')"
  fr_lacks "$l: anonymous GET of the object" "$SECRET_VAL" "$(fr_body "$B/act/vault/1")"
  fr_lacks "$l: bob's GET of the object" "$SECRET_VAL" "$(fr_body "${FBOB[@]}" "$B/act/vault/1")"
  fr_lacks "$l: a listing filter on it matches nothing for bob" "vault/1" "$(fr_body "${FBOB[@]}" "$B/act?prefix=vault/&filter=secret%3D$SECRET_VAL")"
  fr_has   "$l: the owner still reads it" "$SECRET_VAL" "$(fr_body "${FA[@]}" "$B/act/vault/1")"
  fr_eq    "$l: a verb whose blob reads fine still runs" "open" "$(fr_probe 'getat vault/1 note')"
}

# reset_secret : the owner restores the value, so a write a buggy host accepted does not confound the next phase.
fr_reset_secret() { fr_st "${FA[@]}" -X PUT -H "$JA" -d "{\"secret\":\"$SECRET_VAL\"}" "$B/act/vault/1" >/dev/null; }

# writes <label> : bob's verb and data-plane writes of the owner-only property are refused.
fr_writes() {
  local l="$1" code
  fr_lacks "$l: bob's verb write of it is refused" "ok" "$(fr_probe 'setat vault/1 secret hacked')"
  code="$(fr_st "${FBOB[@]}" -X PUT -H "$JA" -d '{"secret":"hacked"}' "$B/act/vault/1")"
  case "$code" in 2??) bad "$l: bob's data-plane write of it was accepted ($code)";; *) ok "$l: bob's data-plane write of it is refused ($code)";; esac
}

# fenced <label> <retry-after expected> : the declaring verb answers 503 `unavailable`.
fr_fenced() {
  fr_eq    "$1: the declaring verb answers 503, not 404" 503 "$(fr_st "${FBOB[@]}" -X POST "$B/act/vault/1:open")"
  fr_has   "$1: the code is unavailable" "unavailable" "$(fr_body "${FBOB[@]}" -X POST "$B/act/vault/1:open")"
  fr_eq    "$1: Retry-After" "$2" "$(fr_ra "${FBOB[@]}" -X POST "$B/act/vault/1:open")"
}


fenced_record() {
  local ISO=process BLOB SHA
  say "fenced record (isolation=$ISO): seed"
  [ -f "$PC_PROBE" ] && [ -f "$WC" ] || { bad "fenced record: $PC_PROBE or $WC is not built (scripts/build-examples.sh)"; return 1; }
  stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-verb-contract.XXXXXX")"
  fr_start || return 1
  [ "$(fr_st "${FA[@]}" -X PUT -H "$JA" -d "{\"secret\":\"$SECRET_VAL\",\"note\":\"open\",\"\$policy\":{\"read\":[\"public\"],\"write\":[\"public\"],\"delete\":[\"owner\"]}}" "$B/act/vault/1")" = 201 ] && ok "alice creates vault/1" || bad "alice creates vault/1"
  fr_eq "alice deploys the declaring verb" 201 "$(fr_st -g "${FA[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=vault/{id}:open&kind=action&exec=public&wall_ms=30000")"
  fr_eq "bob deploys the probe" 201 "$(fr_st -g "${FBOB[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$PC_PROBE" "$B/act/modules?verb=bp/{id}:probe&kind=action&exec=public&wall_ms=30000&object=allow")"
  fr_eq "bob deploys a bound reader" 201 "$(fr_st -g "${FBOB[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$PC_PROBE" "$B/act/modules?verb=vault/{id}:peek&kind=action&exec=public&wall_ms=30000&object=allow")"
  fr_eq "alice declares secret owner-only" 204 "$(fr_st -g "${FA[@]}" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"secret","acl":{"read":["owner"],"write":["owner"]}}]}' "$B/act/vault/{id}:open/props")"
  fr_readers "$ISO control"
  SHA=$(shasum -a 256 "$WC" | cut -d' ' -f1)
  BLOB=$(find "$DATA" -name "$SHA.wasm" -type f | head -1)
  [ -n "$BLOB" ] && ok "found the declaring verb's blob (${BLOB#"$DATA"/})" || { bad "no blob file for $SHA under $DATA"; return 1; }
  cp "$BLOB" "$RUN_DIR/blob.orig"
  say "fenced record (isolation=$ISO): blob file removed"
  rm -f "$BLOB"
  fr_readers "$ISO removed"; fr_fenced "$ISO removed" "-"; fr_writes "$ISO removed"; fr_reset_secret
  say "fenced record (isolation=$ISO): blob bytes overwritten"
  printf 'not the component' > "$BLOB"
  fr_readers "$ISO overwritten"; fr_fenced "$ISO overwritten" "-"
  say "fenced record (isolation=$ISO): blob restored"
  cp "$RUN_DIR/blob.orig" "$BLOB"
  fr_start || return 1
  fr_reset_secret
  fr_eq "$ISO healed: the verb runs again" 200 "$(fr_st "${FBOB[@]}" -X POST --data 'a b c' "$B/act/vault/1:open")"
  fr_readers "$ISO healed"
}

# ---- the off switch for HTTP-shaped verbs ----------------------------------------------------------
os_start() { local sw="$1"; shift; boot_same RESTACT_VERB_HTTP_HANDLERS="$sw" RESTACT_MCP=1 RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 "$@"; }
os_mcp() { # TOOL ARGS-JSON -> the raw JSON-RPC body
  curl -gs -X POST -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"$1\",\"arguments\":$2}}" "$B/mcp"
}
OS_LIST='{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_verbs","arguments":{}}}'
os_marker() { curl -gs "$B/act/hooklog" | grep -q "$1"; }   # the lifecycle-hook example records the body it was given
offsw_backend() { # <label> [KEY=VAL...]
  local p="$1"; shift
  local run="offsw:run" ns="offs$$" r sid out inner outer acc
  inner="${ns}i:run"; outer="${ns}o:run"; acc="${ns}a"
  [ -f "$HOOK" ] || { bad "[$p] $HOOK is not built (scripts/build-examples.sh)"; return 1; }
  stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-verb-contract.XXXXXX")"

  say "[$p] switch on: store an HTTP action, an HTTP hook, a composition and an accessor, and run them (the controls)"
  os_start 1 "$@" || return 1
  code "[$p] deploy $run as an HTTP verb" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$HOOK" "$B/act/modules?verb=$run&kind=action&exec=public&object=allow&http=true&$WALL"
  code "[$p] deploy hk/{id}:onCreate as an HTTP hook" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$HOOK" "$B/act/modules?verb=hk/%7Bid%7D:onCreate&kind=action&object=allow&http=true&$WALL"
  code "[$p] control: POST $run -> 200" 200 -X POST --data-binary 'MARK-on' "$B/act/$run"
  os_marker MARK-on && ok "[$p] control: the verb ran (its marker is on hooklog)" || bad "[$p] control: the verb left no marker"
  code "[$p] control: PUT hk/1 -> 201" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/hk/1"
  os_marker 'hk/1' && ok "[$p] control: the hook fired" || bad "[$p] control: the hook did not fire"
  body "[$p] control: discovery lists $run" "\"$run\"" "$B/.well-known/restact"
  body "[$p] control: /openapi.json documents $run" "$run" "$B/openapi.json"
  body "[$p] control: discovery advertises verb-http-handler" '"verb-http-handler"' "$B/.well-known/restact"
  body "[$p] control: list_verbs holds $run" "$run" -X POST -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' -d "$OS_LIST" "$B/mcp"
  if [ "$HAVE_JS" = 1 ]; then
    code "[$p] deploy the inner HTTP verb" 201 -X POST -H "$JSCT" --data-binary 'function invoke(i){ return "inner-ran"; }' \
      "$B/act/modules?verb=$inner&kind=function&lang=text/javascript&http=true&exec=public&$WALL"
    code "[$p] deploy a plain outer verb that composes it" 201 -X POST -H "$JSCT" --data-binary "function invoke(i){ return compose(\"$inner\", \"{}\"); }" \
      "$B/act/modules?verb=$outer&kind=action&lang=text/javascript&exec=public&calls=$inner&$WALL"
    code "[$p] deploy an HTTP get accessor" 201 -X POST -H "$JSCT" --data-binary 'function invoke(i){ return "accessor-ran"; }' \
      "$B/act/modules?verb=$acc/%7Bid%7D:get&kind=function&lang=text/javascript&http=true&redirects=none&object=allow&exec=public&$WALL"
    body "[$p] control: the composition runs with the switch on" inner-ran -X POST -H "$JA" -d '{}' "$B/act/$outer"
    body "[$p] control: the accessor dispatches with the switch on" accessor-ran "$B/act/$acc/x1"
  fi

  say "[$p] restart with the switch off"
  os_start 0 "$@" || return 1
  r="$(curl -gs -w '\n%{http_code}' -X POST --data-binary 'MARK-off' "$B/act/$run")"
  [ "${r##*$'\n'}" = 501 ] && ok "[$p] POST $run -> 501" || bad "[$p] POST $run: wanted 501, got ${r##*$'\n'}"
  case "$r" in *'"restact_code":"unsupported-feature"'*) ok "[$p] 501 is unsupported-feature";; *) bad "[$p] 501 lacks unsupported-feature: $r";; esac
  case "$r" in *verb-http-handler*) ok "[$p] 501 names verb-http-handler";; *) bad "[$p] 501 does not name the token: $r";; esac
  os_marker MARK-off && bad "[$p] the refused verb ran" || ok "[$p] the refused verb did not run"
  code "[$p] GET $run (an action) -> 405, as with the switch on" 405 "$B/act/$run"
  code "[$p] PUT hk/2 still -> 201 (the write is kept)" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/hk/2"
  os_marker 'hk/2' && bad "[$p] the hook fired with the switch off" || ok "[$p] the hook did not fire"
  nbody "[$p] discovery omits $run" "\"$run\"" "$B/.well-known/restact"
  nbody "[$p] discovery omits the hook verb" 'hk/{id}:onCreate' "$B/.well-known/restact"
  nbody "[$p] discovery does not advertise verb-http-handler" '"verb-http-handler"' "$B/.well-known/restact"
  nbody "[$p] /openapi.json omits $run" "$run" "$B/openapi.json"
  r="$(os_mcp call_action "{\"route\":\"$run\"}")"
  case "$r" in *'"isError":true'*) ok "[$p] the facet's call_action is a tool error";; *) bad "[$p] the facet did not report an error: $r";; esac
  case "$r" in *unsupported-feature*501*|*501*unsupported-feature*) ok "[$p] ... carrying the 501";; *) bad "[$p] the facet error lacks the 501: $r";; esac
  nbody "[$p] list_verbs leaves $run out" "$run" -X POST -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' -d "$OS_LIST" "$B/mcp"
  sid="$(curl -gs -X POST -H "$JA" -d "{\"target\":\"$run\",\"intervalSeconds\":1}" "$B/act/schedules" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
  [ -n "$sid" ] && ok "[$p] a schedule targeting the stored verb registers ($sid)" || bad "[$p] no schedule registered"
  out=
  for _ in $(seq 1 60); do out="$(curl -gs "$B/act/schedules/$sid")"; case "$out" in *'"lastOutcome"'*) break;; esac; sleep 0.5; done
  case "$out" in *'"lastOutcome":"error"'*) ok "[$p] the firing failed";; *) bad "[$p] the firing did not fail: $out";; esac
  case "$out" in *unsupported-feature*) ok "[$p] ... recording the code";; *) bad "[$p] the failed firing lacks the code: $out";; esac
  curl -gs -X DELETE "$B/act/schedules/$sid" >/dev/null
  if [ "$HAVE_JS" = 1 ]; then
    r="$(curl -gs -w '\n%{http_code}' -X POST -H "$JA" -d '{}' "$B/act/$outer")"
    [ "${r##*$'\n'}" = 501 ] && ok "[$p] the composing verb answers 501" || bad "[$p] the composing verb: wanted 501, got $r"
    case "$r" in *unsupported-feature*) ok "[$p] ... as unsupported-feature";; *) bad "[$p] the 501 lacks unsupported-feature: $r";; esac
    case "$r" in *verb-http-handler*) ok "[$p] ... naming verb-http-handler";; *) bad "[$p] the 501 does not name the token: $r";; esac
    case "$r" in *inner-ran*) bad "[$p] the composed verb ran: $r";; *) ok "[$p] the composed verb did not run";; esac
    r="$(curl -gs -w '\n%{http_code}' "$B/act/$acc/x1")"
    [ "${r##*$'\n'}" = 501 ] && ok "[$p] GET through the accessor answers 501" || bad "[$p] the accessor: wanted 501, got $r"
    case "$r" in *verb-http-handler*) ok "[$p] ... naming verb-http-handler";; *) bad "[$p] the accessor 501 does not name the token: $r";; esac
    case "$r" in *accessor-ran*) bad "[$p] the accessor verb ran: $r";; *) ok "[$p] the accessor verb did not run";; esac
  fi

  say "[$p] restart with the switch on: listed again, and it runs"
  os_start 1 "$@" || return 1
  code "[$p] POST $run -> 200 again" 200 -X POST --data-binary 'MARK-again' "$B/act/$run"
  os_marker MARK-again && ok "[$p] it ran" || bad "[$p] it did not run"
  body "[$p] discovery lists $run again" "\"$run\"" "$B/.well-known/restact"
  body "[$p] /openapi.json documents $run again" "$run" "$B/openapi.json"

  say "[$p] a record planted without the stamp is refused and hidden the same way"
  stop_host
  python3 - "$DATA/store/deployments.json" <<'PY'
import json, sys
p = sys.argv[1]
recs = json.load(open(p))
n = 0
for r in recs:
    if r.get("http") is not None:
        r.pop("requires", None)
        n += 1
assert n >= 2, f"expected the stored HTTP records, found {n}"
json.dump(recs, open(p, "w"))
PY
  [ $? -eq 0 ] && ok "[$p] stripped the stamp from the stored records" || { bad "[$p] could not plant the unstamped records"; return 1; }
  os_start 1 "$@" || return 1
  code "[$p] control: the unstamped record runs with the switch on" 200 -X POST --data-binary 'MARK-planted-on' "$B/act/$run"
  os_start 0 "$@" || return 1
  code "[$p] the unstamped record is refused with the switch off" 501 -X POST --data-binary 'MARK-planted-off' "$B/act/$run"
  os_marker MARK-planted-off && bad "[$p] the planted record ran" || ok "[$p] the planted record did not run"
  nbody "[$p] ... and is hidden from discovery" "\"$run\"" "$B/.well-known/restact"
}

# ---- secrets over HTTP (ADR-0087) -------------------------------------------------------------------
# secret_put <auth-header> <name> <JSON body> [curl args...]
secret_put() {
  local ah="$1" name="$2" input="$3"; shift 3
  req -H "$ah" "$@" -X PUT -H "$JA" -d "$input" "$B/secrets/$name"
  no_value
}
# Failure messages print the body, so an answer that holds a value is not kept.
no_value() { case "$BODY" in *sk-test-canary*) BODY="(not shown)"; bad "the answer holds the value" ;; esac; }
version_of() { printf '%s' "$BODY" | sed -n 's/.*"version" *: *"\([^"]*\)".*/\1/p'; }
etag_of() { tr -d '\r' <"$HDR" | sed -n 's/^[Ee][Tt][Aa][Gg]: *//p'; }
want_412() {
  case "$ST:$BODY" in 412:*'"restact_code":"precondition-failed"'*) ok "$1 -> 412 precondition-failed" ;; *) bad "$1: wanted 412 precondition-failed, got $ST $BODY" ;; esac
}
# in_files <needle> <file or dir...>: the fixed string occurs, raw or base64 (how a backend or store may hold bytes).
in_files() { local needle="$1"; shift; grep -rqF -e "$needle" -e "$(printf '%s' "$needle" | openssl base64 -A)" "$@" 2>/dev/null; }
# audits <op> <name> <outcome>: how many audit lines of the log say so.
audits() { grep -cE "^secrets-audit: op=$1 path=$2 principal=alice outcome=$3 ts=[0-9]+$" "$LOG"; }
secret_cells() { # <label> [KEY=VAL...]
  local p="$1"; shift
  local sec="$RUN_DIR/secrets-$p.json" name="sm/1/s" v1 v2 v3 e1 e2 before i k="sk-test-canary-$p"
  printf '{}' >"$sec"; chmod 600 "$sec"
  start_ws RESTACT_SECRETS_URL="file:$sec" RESTACT_LOG=trace RESTACT_ACCESS_LOG=1 "$@" || return 1
  secret_put "$AH" "$name" "{\"value\":\"$k-1\"}"; want_status "[$p] a PUT creates a secret" 201; v1="$(version_of)"; e1="$(etag_of)"
  secret_put "$AH" "$name" "{\"value\":\"$k-2\"}"; want_status "[$p] a PUT of a value rotates it" 200; v2="$(version_of)"; e2="$(etag_of)"
  [ -n "$v1" ] && [ -n "$v2" ] && [ "$v1" != "$v2" ] && ok "[$p] each value gets a new version ($v1, $v2)" || bad "[$p] versions: '$v1' then '$v2'"
  [ -n "$e1" ] && [ -n "$e2" ] && [ "$e1" != "$e2" ] && ok "[$p] ...and a new ETag" || bad "[$p] ETags: '$e1' then '$e2'"
  before="$(cat "$sec")"
  secret_put "$AH" "$name" "{\"value\":\"$k-3\"}" -H "If-Match: $e1"; want_412 "[$p] a stale If-Match"
  secret_put "$AH" "$name" "{\"value\":\"$k-3\"}" -H 'If-None-Match: *'; want_412 "[$p] If-None-Match: * on a stored secret"
  [ "$(cat "$sec")" = "$before" ] && ok "[$p] a failed precondition sends nothing to the backend" || bad "[$p] a refused PUT changed the backend"
  secret_put "$AH" "$name" "{\"value\":\"$k-4\"}" -H "If-Match: $e2"; want_status "[$p] a matching If-Match" 200; v3="$(version_of)"
  secret_put "$AH" "sm/1/zero" "{\"value\":\"$k-5\"}" -H 'If-None-Match: *'; want_status "[$p] If-None-Match: * at a free name" 201

  before="$(cat "$sec")"
  i="{\"value\":\"$k-6\"}"
  secret_put "$AH" "$name" "$i" -H "$FIELD: none"; want_400 "[$p] a PUT with $FIELD"
  req -H "$AH" -X PUT -H "$JA" -d "$i" "$B/secrets/$name?version=$v3"; no_value; want_400 "[$p] a PUT with a query parameter"
  secret_put "$AH" "$name" "{\"value\":\"$k-6\",\"ifVersion\":\"$v3\"}"; want_400 "[$p] an unknown member"
  secret_put "$AH" "$name" '{"value":null}'; want_400 "[$p] a null value"
  secret_put "$AH" "$name:seal" "$i"; want_400 "[$p] a verb name after a secret"
  req -H "$AH" -X PUT -H 'Content-Type: application/octet-stream' -d "$k-6" "$B/secrets/$name"; no_value; want_status "[$p] a PUT of bytes" 415
  req -H "$AH" -X POST -H "$JA" -d "$i" "$B/secrets/$name"; no_value; want_status "[$p] a POST" 405
  [ "$(cat "$sec")" = "$before" ] && ok "[$p] no refused request reached the backend" || bad "[$p] a refused request changed the backend"
  secret_put "$AH" "$name" '{"connectors":["sm/1/connectors/c"]}'; want_status "[$p] control: a PUT of a list" 200
  [ "$(version_of)" = "$v3" ] && ok "[$p] refused requests and a PUT of a list leave the version" || bad "[$p] the version was $v3, now $BODY"
  # The two fields have no effect here: each PUT runs, in the request, and a repeat runs again.
  secret_put "$AH" "$name" "{\"value\":\"$k-7\"}" -H 'Idempotency-Key: put-1' -H 'Prefer: respond-async'; want_status "[$p] a PUT with Idempotency-Key and Prefer" 200; v1="$(version_of)"
  secret_put "$AH" "$name" "{\"value\":\"$k-8\"}" -H 'Idempotency-Key: put-1' -H 'Prefer: respond-async'; want_status "[$p] ...and another with the same key" 200; v2="$(version_of)"
  [ -n "$v2" ] && [ "$v1" != "$v2" ] && ok "[$p] ...ran as well" || bad "[$p] the second PUT did not run: '$v1' then '$v2'"
  req -H "$AH" "$B/secrets/$name"; want_status "[$p] a GET" 200
  case "$BODY" in *"$k"*|*'"value"'*) bad "[$p] the GET shows a value" ;; *) ok "[$p] the GET shows no value" ;; esac
  [ "$(audits create "$name" ok)" = 1 ] && [ "$(audits rotate "$name" ok)" = 4 ] && [ "$(audits update "$name" ok)" = 1 ] && [ "$(audits get "$name" ok)" = 1 ] \
    && ok "[$p] each request wrote one audit line" || bad "[$p] audit lines: $(grep '^secrets-audit:' "$LOG")"

  # Names are paths, and a secret, a longer name and an object at either path are four different things.
  put_obj "$AH" "$name" '{"note":"twin"}'; put_obj "$AH" "$name/deep" '{"note":"twin-deep"}'
  secret_put "$AH" "$name/deep" "{\"value\":\"$k-9\"}"; want_status "[$p] a secret below another's name" 201
  req -H "$AH" -X DELETE "$B/secrets/$name"; want_status "[$p] a DELETE" 204
  req -H "$AH" "$B/secrets/$name"; want_status "[$p] ...and the secret is gone" 404
  req -H "$AH" "$B/secrets/$name/deep"; want_status "[$p] ...the one below it stays" 200
  get_has "[$p] ...and so does the object at its path" "$AH" "$name" '"note":"twin"'
  in_files "$k-8" "$sec" && bad "[$p] the deleted secret's value is still in the backend file" || ok "[$p] the deleted secret's value left the backend file"

  # The controls show the search can find a canary where the value would leak; an empty log or store fails them.
  curl -gs -o /dev/null -H "$AH" "$B/act/sm/1/log-control-$p"
  put_obj "$AH" "sm/1/plain/control" "{\"note\":\"data-control-$p\"}"
  in_files "log-control-$p" "$LOG" && ok "[$p] control: the search finds a request in the log" || bad "[$p] control: the log does not show a request, so it proves nothing"
  in_files "data-control-$p" "$DATA" && ok "[$p] control: the search finds a stored value in the data directory" || bad "[$p] control: the data directory search found nothing"
  in_files "$k-9" "$sec" && ok "[$p] control: the search finds the stored value in the backend file" || bad "[$p] control: the backend file does not hold the value"
  for i in 1 2 3 4 5 6 7 8 9; do
    in_files "$k-$i" "$LOG" && bad "[$p] canary $i is in the host log" || ok "[$p] canary $i is not in the host log"
    in_files "$k-$i" "$DATA" && bad "[$p] canary $i is in the data directory" || ok "[$p] canary $i is not in the data directory"
  done
}

# `seal` is an ordinary verb name, called and composed, also where secrets are in service.
seal_name_cells() { # <label> [KEY=VAL...]
  local p="$1"; shift
  if [ "$HAVE_JS" != 1 ]; then echo "  (skip) [$p] the seal name cells need $JS_RUNNER"; return; fi
  local sec="$RUN_DIR/seal-name-$p.json" stored="sm/1/notes/stored"
  printf '{}' >"$sec"; chmod 600 "$sec"
  start_ws RESTACT_SECRETS_URL="file:$sec" "$@" || return 1
  dep js "$AH" "$stored:seal" action 'function invoke(i){ return "stored-ran"; }'
  act "$AH" "$stored:seal" x; want_status "[$p] a deployed verb named seal runs" 200
  dep js "$AH" "sealname$p:act" action "$COMPOSER" "&calls=$stored:seal"
  act "$AH" "sealname$p:act" "$stored:seal x"; want_status "[$p] ...and composed" 200
  act "$AH" "sm/1/none/x:seal" x; want_status "[$p] where nobody deployed one it is absent" 404
}

# ---- GET <verb>/access ------------------------------------------------------------------------------
# want_access DESC AUTH-HEADER ROUTE READ EXECUTE: a 200 with exactly the six members, marked no-store.
want_access() {
  req -H "$2" "$B/act/$3/access"
  if [ "$ST" = 200 ] && printf '%s' "$BODY" | python3 -c 'import json,sys
r, x = (v == "true" for v in sys.argv[2:4])
sys.exit(0 if json.load(sys.stdin) == {"route": sys.argv[1], "kind": "action", "runsAs": "caller", "invoker": False, "read": r, "execute": x} else 1)' "$3" "$4" "$5" 2>/dev/null; then
    ok "$1: read $4, execute $5"
  else
    bad "$1: wanted read $4 and execute $5, got $ST $BODY"
  fi
  tr -d '\r' <"$HDR" | grep -qi '^cache-control:.*no-store' && ok "$1: no-store" || bad "$1: no Cache-Control: no-store"
}
verb_access_cells() { # <label> [KEY=VAL...]
  local p="$1"; shift
  if [ "$HAVE_JS" != 1 ] || ! command -v python3 >/dev/null 2>&1; then echo "  (skip) [$p] the verb access cells need $JS_RUNNER and python3"; return; fi
  local route="vaccess/$p:go" ch dh meta
  ch="Authorization: Bearer $(mint carol)"; dh="Authorization: Bearer $(mint dave)"
  start_ws "$@" || return 1
  dep js "$AH" "$route" action 'function invoke(i){ return "ran"; }'
  req -H "$AH" -X PUT -H "$JA" -d '{"read":["owner","sub:bob"],"execute":["owner","sub:carol"]}' "$B/act/$route/policy"
  want_2xx "[$p] the owner shares the verb"
  want_access "[$p] an execute-only caller" "$ch" "$route" false true
  act "$ch" "$route" x; want_status "[$p] ...and runs it" 200
  req -H "$ch" "$B/act/$route/meta"; [ "$ST" != 200 ] && ok "[$p] ...and reads no meta" || bad "[$p] an execute-only caller read meta: $BODY"
  want_access "[$p] a reader" "$BH" "$route" true false
  act "$BH" "$route" x; want_status "[$p] ...and may not run it" 403
  req -H "$dh" "$B/act/$route/meta"; meta="$ST"
  req -H "$dh" "$B/act/$route/access"
  if [ "$meta" -ge 400 ] && [ "$ST" = "$meta" ]; then ok "[$p] a stranger gets meta's refusal ($ST)"; else bad "[$p] a stranger: meta $meta, access $ST $BODY"; fi
}

# ---- PUT <verb>/code --------------------------------------------------------------------------------
# leb N: N as an unsigned LEB128, written as printf escapes.
leb() {
  local n="$1" b out=
  while :; do
    b=$((n & 127)); n=$((n >> 7)); [ "$n" != 0 ] && b=$((b | 128))
    out="$out$(printf '\\x%02x' "$b")"; [ "$n" = 0 ] && break
  done
  printf '%s' "$out"
}
# pad_to OUT LEN: a valid component of exactly LEN bytes, $WC plus one custom section.
pad_to() {
  local room w p l
  room=$(($2 - $(wc -c < "$WC") - 1))
  for w in 1 2 3 4 5; do p=$((room - w)); l="$(leb "$p")"; [ $((${#l} / 4)) = "$w" ] && break; done
  { cat "$WC"; printf '\x00'; printf '%b' "$l"; printf '\x03pad'; head -c $((p - 4)) /dev/zero; } > "$1"
}
# code_tag ROUTE [CURL-ARGS...]: the ETag GET <verb>/code answers.
code_tag() { local r="$1"; shift; curl -gs -D - -o /dev/null "$@" "$B/act/$r/code" | tr -d '\r' | awk 'tolower($1)=="etag:" {print $2}'; }
# cp_run DESC ROUTE WANT: a call of the verb answers a body holding WANT.
cp_run() { body "$1" "$3" -X POST -H 'Content-Type: text/plain' --data-binary 'two words' "$B/act/$2"; }
cp_cells() { # <label> [the host's boot variables, for the restart]
  local p="$1"; shift
  local a="codeput-$p/a:run" b="codeput-$p/b:run" big="$RUN_DIR/over.wasm" bigjs="$RUN_DIR/over.js" tag runner
  local W=(-H 'Content-Type: application/wasm' --data-binary "@$WC") S=(-H "$JSCT" --data-binary 'function invoke(i){ return "new" }')
  if [ ! -f "$WC" ]; then bad "[$p] $WC is not built (scripts/build-examples.sh)"; return; fi
  pad_to "$big" 10485761
  [ "$(wc -c < "$big")" = 10485761 ] && ok "[$p] the oversized component is one byte over" || bad "[$p] the padded component has the wrong size"
  { printf 'function invoke(i){ return "big" }\n//'; head -c 10485760 /dev/zero | tr '\0' a; } > "$bigjs"
  for r in "$a" "$b"; do
    code "[$p] deploy a script verb $r" 201 -X POST -H "$JSCT" --data-binary 'function invoke(i){ return "old" }' "$B/act/modules?verb=$r&kind=action&lang=text/javascript&$WALL"
  done
  tag="$(code_tag "$a")"

  body "[$p] an oversized component is refused with the deploy's detail" 'limit is 10485760' -X PUT -H 'Content-Type: application/wasm' --data-binary "@$big" "$B/act/$a/code"
  code "[$p] an oversized component is 413" 413 -X PUT -H 'Content-Type: application/wasm' --data-binary "@$big" "$B/act/$a/code"
  code "[$p] the size answers before a stale If-Match" 413 -X PUT -H 'If-Match: "deadbeef"' -H 'Content-Type: application/wasm' --data-binary "@$big" "$B/act/$a/code"
  code "[$p] an oversized script is 413, as on deploy" 413 -X PUT -H "$JSCT" --data-binary "@$bigjs" "$B/act/$a/code"
  [ "$(code_tag "$a")" = "$tag" ] && ok "[$p] the refused uploads left the code alone" || bad "[$p] the stored code changed"
  cp_run "[$p] the script still runs" "$a" old

  runner="$(code_tag "$a" -H 'Accept: application/wasm')"
  { [ -n "$runner" ] && [ "$runner" != "$tag" ]; } && ok "[$p] control: the runner's hash is another tag" || bad "[$p] control: runner tag '$runner', code tag '$tag'"
  code "[$p] If-Match with the runner's hash is refused" 412 -X PUT -H "If-Match: $runner" "${W[@]}" "$B/act/$b/code"
  cp_run "[$p] nothing was replaced" "$b" old
  code "[$p] If-Match with the current tag admits a component over a script" 204 -X PUT -H "If-Match: $tag" "${W[@]}" "$B/act/$a/code"

  # b gets an unconditional replacement, so the media type cells do not depend on If-Match.
  code "[$p] a component replaces a script" 204 -X PUT "${W[@]}" "$B/act/$b/code"
  nbody "[$p] meta no longer names JavaScript" 'text/javascript' "$B/act/$b/meta"
  body "[$p] meta names application/wasm" '"sourceMediaType":"application/wasm"' "$B/act/$b/meta"
  boot_same "$@" || return
  nbody "[$p] after a restart meta does not name JavaScript" 'text/javascript' "$B/act/$b/meta"
  cp_run "[$p] after a restart the component runs" "$b" '2'

  tag="$(code_tag "$b")"
  code "[$p] If-Match with a stale tag refuses a script over a component" 412 -X PUT -H 'If-Match: "deadbeef"' "${S[@]}" "$B/act/$b/code"
  code "[$p] If-Match with the current tag admits a script over a component" 204 -X PUT -H "If-Match: $tag" "${S[@]}" "$B/act/$b/code"
  cp_run "[$p] the new script runs" "$b" new
  rm -f "$big" "$bigjs"
}

# ---- a second colon in a route or a calls entry ------------------------------------------------------
# refused_param DESC PARAM CURL-ARGS...: 400 invalid-input naming the deploy parameter at fault.
refused_param() {
  local d="$1" w="$2"; shift 2; local out c g
  out="$(curl -gs -w '\n%{http_code}' "$@")"; c="${out##*$'\n'}"; g="${out%$'\n'*}"
  if [ "$c" = 400 ] && case "$g" in *invalid-input*) true;; *) false;; esac \
    && case "$g" in *"\"parameter\":\"$w\""*) true;; *) false;; esac; then
    ok "$d (400 invalid-input, parameter $w)"
  else bad "$d - wanted 400 invalid-input with parameter $w, got $c: ${g:0:200}"; fi
}
colon_cells() {
  local p="$1" t q
  t="cl$p$$"
  local m=(-X POST -H 'Content-Type: application/wasm' --data-binary "@$PC_PROBE")
  q="kind=action&exec=public&$WALL"

  say "[$p] a route with a second colon, and a calls entry with one, are refused"
  code "[$p] control: deploy $t:one" 201 "${m[@]}" "$B/act/modules?verb=$t:one&$q"
  code "[$p] control: deploy $t:two" 201 "${m[@]}" "$B/act/modules?verb=$t:two&$q"
  refused_param "[$p] deploy of $t:b:c" verb "${m[@]}" "$B/act/modules?verb=$t:b:c&$q"
  refused_param "[$p] deploy with the calls list encoded as a whole" calls "${m[@]}" "$B/act/modules?verb=$t:enc&$q&calls=$t:one%2C$t:two"
  code "[$p] control: calls separated by a plain comma deploys" 201 "${m[@]}" "$B/act/modules?verb=$t:both&$q&calls=$t:one,$t:two"
  body "[$p] control: discovery lists $t:both" "\"$t:both\"" "$B/.well-known/restact"
  nbody "[$p] the refused route is not listed" "\"$t:b:c\"" "$B/.well-known/restact"
  nbody "[$p] the refused calls deploy is not listed" "\"$t:enc\"" "$B/.well-known/restact"
}

# ---- options a function does not have (ADR-0240) ---------------------------------------------------
# The input picks the call. The answer is "accepted", or what the script caught.
OPT_JS='function invoke(i){ var calls={
    "many": function(){ obj.getManyAt("opt/1",["a"],{maxBytes:4}); },
    "many-bad": function(){ obj.getManyAt("opt/1",["a"],{maxBytes:4,maxbytes:4}); },
    "query": function(){ obj.query({prefix:"opt/",maxBytes:4}); },
    "query-bad": function(){ obj.query({prefix:"opt/",maxByte:4}); },
    "select": function(){ obj.querySelect({prefix:"opt/",properties:["a"],maxBytes:4}); },
    "select-bad": function(){ obj.querySelect({prefix:"opt/",properties:["a"],max_bytes:4}); },
    "compose": function(){ composeLimited("opt:child","x",{wallMs:10000}); },
    "compose-bad": function(){ composeLimited("opt:child","x",{wall_ms:10000}); } };
  try { calls[i](); return "accepted"; } catch (e) { return String(e && e.message); } }'
OPT_PY='def invoke(i):
    try:
        if i == "many":
            obj.get_many_at("opt/1", ["a"], max_bytes=4)
        elif i == "many-bad":
            obj.get_many_at("opt/1", ["a"], maxbytes=4)
        elif i == "query":
            obj.query(prefix="opt/", max_bytes=4)
        elif i == "query-bad":
            obj.query(prefix="opt/", max_byte=4)
        elif i == "select":
            obj.query_select("opt/", ["a"], max_bytes=4)
        elif i == "select-bad":
            obj.query_select("opt/", ["a"], maxBytes=4)
        return "accepted"
    except Exception as e:
        return str(e)'
opt_call() { curl -gs -X POST -H 'Content-Type: text/plain' --data-binary "$2" "$B/act/$1"; }
# opt_refused DESC ROUTE CASE NAME...: the script catches invalid-input, and the text holds each NAME.
opt_refused() {
  local d="$1" g n; g="$(opt_call "$2" "$3")"; shift 3
  for n in invalid-input "$@"; do case "$g" in *"$n"*) ;; *) bad "$d: wanted *$n*, got '${g:0:300}'"; return;; esac; done
  ok "$d"
}
opt_cells() {
  local p="$1" js="optjs:go" py="optpy:go" c
  say "[$p] a misspelled option is invalid-input"
  code "[$p] deploy opt:child" 201 -X POST -H "$JSCT" --data-binary 'function invoke(i){ return i; }' "$B/act/modules?verb=opt:child&kind=action&lang=text/javascript&$WALL"
  code "[$p] deploy $js" 201 -X POST -H "$JSCT" --data-binary "$OPT_JS" "$B/act/modules?verb=$js&kind=action&calls=opt:child&event=deny&lang=text/javascript&$WALL"
  for c in many query select compose; do
    want "[$p] js control: $c with the options it has is accepted" accepted "$(opt_call "$js" "$c")"
  done
  opt_refused "[$p] js getManyAt refuses an option it does not have" "$js" many-bad getManyAt maxbytes
  opt_refused "[$p] js query refuses an option it does not have" "$js" query-bad query maxByte
  opt_refused "[$p] js querySelect refuses an option it does not have" "$js" select-bad querySelect max_bytes
  opt_refused "[$p] js composeLimited refuses a limit it does not have" "$js" compose-bad composeLimited wall_ms
  if [ ! -f "$PY_RUNNER" ]; then bad "[$p] the Python runner is not built (scripts/build-py-runner.sh)"; return; fi
  code "[$p] deploy $py" 201 -X POST -H 'Content-Type: text/x-python' --data-binary "$OPT_PY" "$B/act/modules?verb=$py&kind=action&event=deny&lang=text/x-python&$WALL"
  for c in many query select; do
    want "[$p] py control: $c with the options it has is accepted" accepted "$(opt_call "$py" "$c")"
  done
  opt_refused "[$p] py get_many_at refuses a keyword it does not have" "$py" many-bad get_many_at
  opt_refused "[$p] py query refuses a keyword it does not have" "$py" query-bad query
  opt_refused "[$p] py query_select refuses a keyword it does not have" "$py" select-bad query_select
}

# ---- maxBytes (ADR-0238) ---------------------------------------------------------------------------
mb_write() { # mb_write <label>
  local got; got="$(curl -gs -w ' %{http_code}' -X POST -H 'Content-Type: text/plain' --data-binary abcde "$B/act/mb/o:write")"
  case "$got" in
    *'"restact_code":"object-too-large"'*' 413') ok "[$1] a verb's write over maxBytes is 413 object-too-large" ;;
    *) bad "[$1] a verb's write over maxBytes: wanted 413 object-too-large, got '$got'" ;;
  esac
  body "[$1] and the old value is still stored" '"title":"old"' "$B/act/mb/o"
}
mb_cells() { # mb_cells <label> [KEY=VAL...]
  local p="$1" got; shift
  [ "$HAVE_JS" = 1 ] || return 0
  say "[$p] maxBytes from a verb, before and after a restart"
  boot "$@" && js_up "$p" || return 0
  code "[$p] deploy mb/{id}:write" 201 -X POST -H "$JSCT" --data-binary 'function invoke(i){ obj.set("title", i); return "ok"; }' "$B/act/modules?verb=mb/%7Bid%7D:write&kind=action&lang=text/javascript&$WALL"
  code "[$p] seed mb/o" 201 -X PUT -H "$JA" -d '{"title":"old"}' "$B/act/mb/o"
  got="$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H "$JA" -d '{"dataProperties":[{"name":"title","maxBytes":4,"acl":{"read":["public"],"write":["public"]}}]}' "$B/act/mb/%7Bid%7D:write/props")"
  # Without the declaration the rows below would test nothing.
  [ "$got" = 204 ] || { bad "[$p] declare maxBytes: wanted 204, got $got"; return 0; }
  ok "[$p] declare maxBytes (HTTP 204)"
  mb_write "$p"
  boot_same "$@" && js_up "$p" || return 0
  mb_write "$p after a restart"
  code "[$p] a value that fits is answered after the restart" 200 -X POST -H 'Content-Type: text/plain' --data-binary abcd "$B/act/mb/o:write"
  body "[$p] and stored" '"title":"abcd"' "$B/act/mb/o"
}

# ---- hidden characters in a new path (ADR-0234) ----------------------------------------------------
# refused_path DESC CURL-ARGS...: 400 invalid-input with the character rule's text.
refused_path() {
  local d="$1"; shift; local out c g
  out="$(curl -gs -w '\n%{http_code}' "$@")"; c="${out##*$'\n'}"; g="${out%$'\n'*}"
  if [ "$c" = 400 ] && case "$g" in *invalid-input*"blank character"*|*"blank character"*invalid-input*) true;; *) false;; esac; then
    ok "$d (400 invalid-input)"
  else bad "$d - wanted 400 invalid-input naming the character rule, got $c: ${g:0:200}"; fi
}
line_refused_path() { case "$2" in ERR:invalid-input:*"blank character"*) ok "$1";; *) bad "$1 - wanted ERR:invalid-input naming the character rule, got '${2:0:200}'";; esac; }

# script_path_cells LABEL js|py: a script verb's write to a hidden path. The path is the verb's input.
script_path_cells() {
  local p="$1" t="$2" v lang src runner req hidden g
  v="pc$t$p$$"; hidden="$v/a"$'\xe2\x80\x8b'"b"
  if [ "$t" = js ]; then lang=text/javascript; runner="$JS_RUNNER"; req="${RESTACT_REQUIRE_JS:-0}"
    src='function invoke(i){ try { obj.setAt(i, "k", "v"); return "stored"; } catch (e) { return String(e) + " " + String(e.message); } }'
  else lang=text/x-python; runner="$PY_RUNNER"; req="${RESTACT_REQUIRE_PY:-0}"
    src=$'def invoke(i):\n    try:\n        obj.set_at(i, "k", "v")\n        return "stored"\n    except Exception as e:\n        return repr(e) + " " + str(e)'
  fi
  if [ ! -f "$runner" ]; then
    if [ "$req" = 1 ]; then bad "[$p] $runner missing but the $t tier is required"; else echo "  (skip) [$p] $t runner not built"; fi
    return
  fi
  code "[$p] deploy the $t writer" 201 -X POST -H "Content-Type: $lang" --data-binary "$src" \
    "$B/act/modules?verb=$v/%7Bid%7D:w&kind=action&lang=$lang&exec=public&object=allow&$WALL"
  code "[$p] seed $v/home" 201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/$v/home"
  want "[$p] control: the $t verb creates a plain path" stored "$(curl -gs -X POST -H 'Content-Type: text/plain' --data-binary "$v/plain" "$B/act/$v/home:w")"
  g="$(curl -gs -X POST -H 'Content-Type: text/plain' --data-binary "$hidden" "$B/act/$v/home:w")"
  want "[$p] the $t verb's set-at of a hidden path is refused" 'blank character' "$g"
  code "[$p] the $t verb stored nothing" 404 "$B/act/$v/a%E2%80%8Bb"
}

path_cells() {
  local p="$1" t g q zw
  t="hc$p$$"; zw=$'\xe2\x80\x8b'

  say "[$p] a new object path with a hidden character is refused on the data plane"
  refused_path "[$p] PUT with a zero width space" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$t/a%E2%80%8Bb"
  refused_path "[$p] PUT with a line break" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$t/a%0Ab"
  refused_path "[$p] PUT with a no-break space" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$t/a%C2%A0b"
  refused_path "[$p] PUT with a space at the end" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$t/ab%20"
  refused_path "[$p] binary PUT with a zero width space" -X PUT -H 'Content-Type: image/png' --data-binary 'bytes' "$B/act/$t/c%E2%80%8Bd"
  code "[$p] the refused object was not stored" 404 "$B/act/$t/a%E2%80%8Bb"
  code "[$p] the refused binary object was not stored" 404 "$B/act/$t/c%E2%80%8Bd"
  # U+0645 U+200C U+0645: a joiner between letters of a script that uses it.
  code "[$p] control: a joiner inside a Persian name creates" 201 -X PUT -H "$JA" -d '{"k":"1"}' "$B/act/$t/%D9%85%E2%80%8C%D9%85"

  say "[$p] a verb creating an object at a hidden path is refused"
  dp_deploy "[$p] deploy the probe as $t/{id}:wrun" "$t"
  code "[$p] seed $t/home" 201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/$t/home"
  g="$(run_probe "$t/home" "multi
setat $t/e${zw}f k v
setbytesat $t/g${zw}h text/plain x
setat $t/plain k v")"
  line_refused_path "[$p] set-at of a hidden path" "$(printf '%s\n' "$g" | sed -n 1p)"
  line_refused_path "[$p] set-bytes-at of a hidden path" "$(printf '%s\n' "$g" | sed -n 2p)"
  want "[$p] control: set-at of a plain path" 'ok' "$(printf '%s\n' "$g" | sed -n 3p)"
  code "[$p] set-at stored nothing" 404 "$B/act/$t/e%E2%80%8Bf"
  code "[$p] set-bytes-at stored nothing" 404 "$B/act/$t/g%E2%80%8Bh"

  say "[$p] a route and a calls entry with a hidden character are refused"
  local m=(-X POST -H 'Content-Type: application/wasm' --data-binary "@$PC_PROBE")
  q="kind=action&exec=public&$WALL"
  refused_param "[$p] deploy on a hidden route" verb "${m[@]}" "$B/act/modules?verb=$t/r%E2%80%8B:run&$q"
  refused_param "[$p] deploy with a hidden calls entry" calls "${m[@]}" "$B/act/modules?verb=$t:calls&$q&calls=$t/x%E2%80%8B:run"
  nbody "[$p] the refused calls deploy is not listed" "\"$t:calls\"" "$B/.well-known/restact"
  code "[$p] control: deploy on a plain route" 201 "${m[@]}" "$B/act/modules?verb=$t:plain&$q&calls=$t:other"
}

# ---- drivers ---------------------------------------------------------------------------------------
# The unauthenticated hosts share one boot per backend: with no auth configured the object binding already defaults to implicit,
# so the cap cells (no variables), the CORS cells and the queued-job cells (implicit, JS tier) run on identical effective configuration.
js_up() { curl -gs "$B/.well-known/restact" | grep -q 'text/javascript' || { bad "[$1] the JS tier is not up (see $LOG)"; return 1; }; }
noauth_cells() { # <label>
  local p="$1"
  if [ -f "$PC_PROBE" ]; then pc_matrix "$p"; depth_cells "$p"; colon_cells "$p"; path_cells "$p"; else bad "[$p] $PC_PROBE is not built (scripts/build-examples.sh)"; fi
  if [ "$HAVE_JS" = 1 ]; then js_up "$p" && { pg_matrix "$p"; jp_cells "$p"; wg_cells "$p"; opt_cells "$p"; script_path_cells "$p" js; script_path_cells "$p" py; }; fi
}
ws_discovery() { curl -gs "$B/.well-known/restact" | grep -q '"invocation-write-scope"' && ok "[$1] discovery advertises invocation-write-scope" || bad "[$1] discovery does not advertise invocation-write-scope"; }

say "Unauthenticated host, in-process"
boot RESTACT_CORS_ALLOW_ORIGIN="$PRESET" && noauth_cells inproc && { [ "$HAVE_JS" = 0 ] || cp_cells inproc RESTACT_CORS_ALLOW_ORIGIN="$PRESET"; }
say "Unauthenticated host, under process isolation"
boot RESTACT_CORS_ALLOW_ORIGIN="$PRESET" RESTACT_ISOLATION=process && noauth_cells isolation && { [ "$HAVE_JS" = 0 ] || cp_cells isolation RESTACT_CORS_ALLOW_ORIGIN="$PRESET" RESTACT_ISOLATION=process; }
if [ "$HAVE_JS" = 1 ]; then
  say "Unauthenticated host, under atomic-invocation (a failed call's writes are discarded)"
  if boot RESTACT_CONSISTENCY=atomic-invocation && js_up atomic; then
    jp_cells atomic
    # Atomic: a job's write commits with a call that succeeds, and a call that fails in a job discards every write, the job's too.
    jp_dep "atomicok/{id}:ok" 'function invoke(i){ obj.set("pre", 1); Promise.resolve().then(function(){ obj.set("late", 1); }); return "done"; }'
    jp_done "[atomic] a call whose job writes" "atomicok/1:ok"
    jp_has "[atomic] the entry's write committed" "atomicok/1" '"pre":1'
    jp_has "[atomic] the job's write committed with it" "atomicok/1" '"late":1'
    jp_dep "atomicfail/{id}:fail" 'function invoke(i){ obj.set("pre", 1); Promise.resolve().then(function(){ obj.set("late", 1); Promise.reject(new Error("x")); }); return "done"; }'
    jp_422 "[atomic] a job leaves a rejection unhandled" "atomicfail/1:fail"
    jp_lacks "[atomic] the pre-return write was discarded" "atomicfail/1" '"pre":1'
    jp_lacks "[atomic] the job's write was discarded" "atomicfail/1" '"late":1'
    jp_dep "atomicstop/{id}:stop" 'function invoke(i){ obj.set("pre", 1); Promise.resolve().then(function(){ obj.set("late", 1); try { new ArrayBuffer(1073741824); } catch (e) {} obj.set("after", 1); }); return "done"; }'
    jp_status "[atomic] a heap refusal in a job" "atomicstop/1:stop" 507 memory-limit
    jp_lacks "[atomic] nothing of the failed call committed" "atomicstop/1" '"pre":1'
    jp_lacks "[atomic] no write after the refusal" "atomicstop/1" after

  fi
fi

say "Attested codes, in-process"
start_att && att_matrix inproc
say "Attested codes, under process isolation"
# Dumpable, so the host-environment cell can read the parent's environment back.
start_att RESTACT_ISOLATION=process RESTACT_PARENT_DUMPABLE=1 && att_matrix isolation

say "Write scope, in-process"
start_ws && ws_fixtures_ok && { ws_discovery inproc; ws_matrix inproc; ws_extras inproc; }
say "Write scope, under process isolation"
start_ws RESTACT_ISOLATION=process && ws_fixtures_ok && { ws_discovery isolation; ws_matrix isolation; ws_extras isolation; }
say "Write scope, atomic-invocation in-process"
start_ws RESTACT_CONSISTENCY=atomic-invocation && ws_fixtures_ok && { ws_discovery atomic; ws_matrix atomic; ws_conformance_group atomic; }
say "Write scope, atomic-invocation under process isolation"
start_ws RESTACT_CONSISTENCY=atomic-invocation RESTACT_ISOLATION=process && ws_fixtures_ok && { ws_discovery isoatomic; ws_matrix isoatomic; ws_conformance_group isoatomic; }
# The connector cells run in-process only: the llm capability is refused under process isolation (ADR-0095 D7).
say "Write scope, typed connector refused before anything is sent"
ws_connector_cells inproc

say "Secrets over HTTP"
secret_cells inproc
secret_cells isolation RESTACT_ISOLATION=process

say "The verb name seal"
seal_name_cells inproc
seal_name_cells isolation RESTACT_ISOLATION=process

policy_graph_cells inproc
policy_graph_cells isolation RESTACT_ISOLATION=process

say "Verb access for the caller"
verb_access_cells inproc
verb_access_cells isolation RESTACT_ISOLATION=process

quota_429 inproc
quota_429 process RESTACT_ISOLATION=process

say "Fenced record under process isolation"
fenced_record

offsw_backend in-proc
offsw_backend iso RESTACT_ISOLATION=process

mb_cells inproc
mb_cells isolation RESTACT_ISOLATION=process

say "Results: $PASS passed, $FAIL failed"
# A run that asserted next to nothing (a group that never booted) must not read as a pass. The floor applies only when
# every tier the rows need is built; without them the rows skip by design and RESTACT_REQUIRE_JS/_PY make that fatal.
if [ "$HAVE_JS" = 1 ] && [ -f "$PY_RUNNER" ] && command -v python3 >/dev/null 2>&1; then
  [ "$PASS" -ge 1200 ] || { echo "only $PASS assertions ran"; exit 1; }
else
  echo "note: the assertion floor is not applied (a runner or python3 is missing, so rows skipped)"
fi
[ "$FAIL" = 0 ] || exit 1
