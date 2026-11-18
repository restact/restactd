#!/usr/bin/env bash
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# The off switch for HTTP-shaped verbs (ADR-0161 D2, D3, D4), end to end on a durable data directory,
# on both executor backends (in-process and RESTACT_ISOLATION=process).
#
# A host with RESTACT_VERB_HTTP_HANDLERS=1 stores an HTTP verb; a restart with the switch off must:
#   (1) answer the `:verb` route 501 unsupported-feature naming verb-http-handler, without running
#       the verb (a marker the verb writes never appears);
#   (2) not fire it as a lifecycle hook, and fail a schedule that targets it, without running it;
#   (3) report a tool error carrying 501 from the MCP facet's invoke_verb, and leave the verb out of
#       its list_verbs;
#   (4) leave it out of discovery and /openapi.json, and list it again after a restart with the
#       switch on, when it runs;
#   (5) refuse and hide a record planted without the stamp the same way (the union with the shape).
# Every cell has its control in the switch-on state, so a renamed route or a moved check breaks it
# loudly instead of passing vacuously.
#
# Composition and accessor dispatch (needs the JS runner; RESTACT_REQUIRE_JS=1 fails without it), each
# with its switch-on control:
#   (6) a plain verb composing a stored HTTP verb gets the mapped 501 naming verb-http-handler, and the
#       composed verb does not run;
#   (7) a GET dispatched to a stored HTTP `get` accessor answers 501 the same way, without running it.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

HOOK=examples/lifecycle-hook/target/wasm32-wasip1/release/lifecycle_hook.wasm
B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init http-verb-off-switch; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d: wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d: wanted *$w*, got '$g'";; esac; }
nbody(){ local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d: must not contain *$w*, got '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

# start_host SWITCH [KEY=VAL...] : the same data directory every time, so a restart reloads the records.
start_host() {
  local sw="$1"; shift
  stop_host
  env RESTACT_DATA_DIR="$DATA" RESTACT_VERB_HTTP_HANDLERS="$sw" RESTACT_MCP=1 RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 \
      RESTACT_OBJECT_BINDING=implicit "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

mcp() { # TOOL ARGS-JSON -> the raw JSON-RPC body
  curl -gs -X POST -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"$1\",\"arguments\":$2}}" "$B/mcp"
}

# The marker an invocation leaves: the lifecycle-hook example records the body it was given on `hooklog`.
marker_seen() { curl -gs "$B/v1/hooklog" | grep -q "$1"; }

matrix() {
  local p="$1" run="offsw:run"
  rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-http-verb-off-switch.XXXXXX")"

  say "[$p] switch on: store an HTTP action, an HTTP hook, and run them (the controls)"
  start_host 1 ${ISO:+RESTACT_ISOLATION=process} || return 1
  code "[$p] deploy $run as an HTTP verb" 201 -X POST --data-binary @"$HOOK" "$B/v1/modules?verb=$run&kind=action&exec=public&object=allow&http=true&$WALL"
  code "[$p] deploy hk/{id}:onCreate as an HTTP hook" 201 -X POST --data-binary @"$HOOK" "$B/v1/modules?verb=hk/%7Bid%7D:onCreate&kind=action&object=allow&http=true&$WALL"
  code "[$p] control: POST $run -> 200" 200 -X POST --data-binary 'MARK-on' "$B/v1/$run"
  marker_seen MARK-on && ok "[$p] control: the verb ran (its marker is on hooklog)" || bad "[$p] control: the verb left no marker"
  code "[$p] control: PUT hk/1 -> 201" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/v1/hk/1"
  marker_seen 'hk/1' && ok "[$p] control: the hook fired" || bad "[$p] control: the hook did not fire"
  body "[$p] control: discovery lists $run" "\"$run\"" "$B/.well-known/restact"
  body "[$p] control: /openapi.json documents $run" "$run" "$B/openapi.json"
  body "[$p] control: discovery advertises verb-http-handler" '"verb-http-handler"' "$B/.well-known/restact"
  body "[$p] control: list_verbs holds $run" "$run" -X POST -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' \
    -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_verbs","arguments":{}}}' "$B/mcp"

  say "[$p] restart with the switch off"
  start_host 0 ${ISO:+RESTACT_ISOLATION=process} || return 1
  local r
  r="$(curl -gs -w '\n%{http_code}' -X POST --data-binary 'MARK-off' "$B/v1/$run")"
  [ "${r##*$'\n'}" = 501 ] && ok "[$p] POST $run -> 501" || bad "[$p] POST $run: wanted 501, got ${r##*$'\n'}"
  case "$r" in *'"restact_code":"unsupported-feature"'*) ok "[$p] 501 is unsupported-feature";; *) bad "[$p] 501 lacks unsupported-feature: $r";; esac
  case "$r" in *verb-http-handler*) ok "[$p] 501 names verb-http-handler";; *) bad "[$p] 501 does not name the token: $r";; esac
  marker_seen MARK-off && bad "[$p] the refused verb ran" || ok "[$p] the refused verb did not run"
  code "[$p] GET $run (an action) -> 405, as with the switch on" 405 "$B/v1/$run"

  code "[$p] PUT hk/2 still -> 201 (the write is kept)" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/v1/hk/2"
  marker_seen 'hk/2' && bad "[$p] the hook fired with the switch off" || ok "[$p] the hook did not fire"

  nbody "[$p] discovery omits $run" "\"$run\"" "$B/.well-known/restact"
  nbody "[$p] discovery omits the hook verb" 'hk/{id}:onCreate' "$B/.well-known/restact"
  nbody "[$p] discovery does not advertise verb-http-handler" '"verb-http-handler"' "$B/.well-known/restact"
  nbody "[$p] /openapi.json omits $run" "$run" "$B/openapi.json"

  r="$(mcp invoke_verb "{\"route\":\"$run\"}")"
  case "$r" in *'"isError":true'*) ok "[$p] the facet's invoke_verb is a tool error";; *) bad "[$p] the facet did not report an error: $r";; esac
  case "$r" in *unsupported-feature*501*|*501*unsupported-feature*) ok "[$p] ... carrying the 501";; *) bad "[$p] the facet error lacks the 501: $r";; esac
  nbody "[$p] list_verbs leaves $run out" "$run" -X POST -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' \
    -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_verbs","arguments":{}}}' "$B/mcp"

  local sid
  sid="$(curl -gs -X POST -H "$JA" -d "{\"target\":\"$run\",\"intervalSeconds\":1}" "$B/v1/schedules" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
  [ -n "$sid" ] && ok "[$p] a schedule targeting the stored verb registers ($sid)" || bad "[$p] no schedule registered"
  local out=
  for _ in $(seq 1 60); do
    out="$(curl -gs "$B/v1/schedules/$sid")"
    case "$out" in *'"lastOutcome"'*) break;; esac
    sleep 0.5
  done
  case "$out" in *'"lastOutcome":"error"'*) ok "[$p] the firing failed";; *) bad "[$p] the firing did not fail: $out";; esac
  case "$out" in *unsupported-feature*) ok "[$p] ... recording the code";; *) bad "[$p] the failed firing lacks the code: $out";; esac
  curl -gs -X DELETE "$B/v1/schedules/$sid" >/dev/null

  say "[$p] restart with the switch on: listed again, and it runs"
  start_host 1 ${ISO:+RESTACT_ISOLATION=process} || return 1
  code "[$p] POST $run -> 200 again" 200 -X POST --data-binary 'MARK-again' "$B/v1/$run"
  marker_seen MARK-again && ok "[$p] it ran" || bad "[$p] it did not run"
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
  start_host 1 ${ISO:+RESTACT_ISOLATION=process} || return 1
  code "[$p] control: the unstamped record runs with the switch on" 200 -X POST --data-binary 'MARK-planted-on' "$B/v1/$run"
  start_host 0 ${ISO:+RESTACT_ISOLATION=process} || return 1
  code "[$p] the unstamped record is refused with the switch off" 501 -X POST --data-binary 'MARK-planted-off' "$B/v1/$run"
  marker_seen MARK-planted-off && bad "[$p] the planted record ran" || ok "[$p] the planted record did not run"
  nbody "[$p] ... and is hidden from discovery" "\"$run\"" "$B/.well-known/restact"
}

JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
JSH='Content-Type: text/javascript'

matrix_script() {
  local p="$1" ns="offs$$" r
  rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-http-verb-off-switch.XXXXXX")"
  local inner="${ns}i:run" outer="${ns}o:run" acc="${ns}a"

  say "[$p] switch on: a composed HTTP verb and an HTTP accessor run (the controls)"
  start_host 1 ${ISO:+RESTACT_ISOLATION=process} || return 1
  code "[$p] deploy the inner HTTP verb" 201 -X POST -H "$JSH" --data-binary 'function invoke(i){ return "inner-ran"; }' \
    "$B/v1/modules?verb=$inner&kind=function&lang=text/javascript&http=true&exec=public&$WALL"
  code "[$p] deploy a plain outer verb that composes it" 201 -X POST -H "$JSH" \
    --data-binary "function invoke(i){ return compose(\"$inner\", \"{}\"); }" \
    "$B/v1/modules?verb=$outer&kind=action&lang=text/javascript&exec=public&calls=$inner&$WALL"
  code "[$p] deploy an HTTP get accessor" 201 -X POST -H "$JSH" --data-binary 'function invoke(i){ return "accessor-ran"; }' \
    "$B/v1/modules?verb=$acc/%7Bid%7D:get&kind=function&lang=text/javascript&http=true&redirects=none&object=allow&exec=public&$WALL"
  body "[$p] control: the composition runs with the switch on" inner-ran -X POST -H "$JA" -d '{}' "$B/v1/$outer"
  body "[$p] control: the accessor dispatches with the switch on" accessor-ran "$B/v1/$acc/x1"

  say "[$p] restart with the switch off"
  start_host 0 ${ISO:+RESTACT_ISOLATION=process} || return 1
  r="$(curl -gs -w '\n%{http_code}' -X POST -H "$JA" -d '{}' "$B/v1/$outer")"
  [ "${r##*$'\n'}" = 501 ] && ok "[$p] the composing verb answers 501" || bad "[$p] the composing verb: wanted 501, got $r"
  case "$r" in *unsupported-feature*) ok "[$p] ... as unsupported-feature";; *) bad "[$p] the 501 lacks unsupported-feature: $r";; esac
  case "$r" in *verb-http-handler*) ok "[$p] ... naming verb-http-handler";; *) bad "[$p] the 501 does not name the token: $r";; esac
  case "$r" in *inner-ran*) bad "[$p] the composed verb ran: $r";; *) ok "[$p] the composed verb did not run";; esac
  r="$(curl -gs -w '\n%{http_code}' "$B/v1/$acc/x1")"
  [ "${r##*$'\n'}" = 501 ] && ok "[$p] GET through the accessor answers 501" || bad "[$p] the accessor: wanted 501, got $r"
  case "$r" in *verb-http-handler*) ok "[$p] ... naming verb-http-handler";; *) bad "[$p] the accessor 501 does not name the token: $r";; esac
  case "$r" in *accessor-ran*) bad "[$p] the accessor verb ran: $r";; *) ok "[$p] the accessor verb did not run";; esac
}

say "Build host + guests"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest component lifecycle-hook || { echo "lifecycle-hook build failed"; exit 2; }

ISO= matrix "in-proc"
ISO=1 matrix "iso"

if [ -f "$JS_RUNNER" ]; then
  ISO= matrix_script "in-proc script"
  ISO=1 matrix_script "iso script"
elif [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then
  echo "FAIL: JS runner not built ($JS_RUNNER) but RESTACT_REQUIRE_JS=1: scripts/build-js-runner.sh" >&2; exit 1
else
  echo "skip: JS runner not built, composition and accessor cells not run (scripts/build-js-runner.sh)"
fi

echo; echo "PASS=$PASS FAIL=$FAIL"
[ "$FAIL" -eq 0 ]
