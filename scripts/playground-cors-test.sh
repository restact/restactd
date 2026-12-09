#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# The playground (examples/playground/, served by make playground on :9160) calls the host across
# origins, so the origin list the Makefile's run recipe presets must be enough for it (ADR-0194).
#
# Asserts, on BOTH executor backends (in-process and RESTACT_ISOLATION=process), against a host
# started with the exact RESTACT_CORS_ALLOW_ORIGIN value that "make run" sets:
#   (1) a preflight from http://127.0.0.1:9160 and from http://localhost:9160 is admitted;
#   (2) a deploy and an invoke (function and action) from that origin succeed and carry its
#       Access-Control-Allow-Origin;
#   (3) an unlisted origin is refused 403 on an unsafe method, with no side effect, and gets no
#       Access-Control-Allow-Origin on a preflight;
#   (4) Allow is not in Access-Control-Expose-Headers, so a cross-origin page cannot read a
#       resource's method set.
# The CORS code is unchanged by the site extraction, so this suite guards the preset and the
# exposed-header list rather than new behaviour.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

PORT=$RESTACT_TEST_PORT
B=localhost:$PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init playground-cors; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PG1=http://127.0.0.1:9160
PG2=http://localhost:9160
OTHER=http://127.0.0.1:9161

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port "$PORT"; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

# The value make run presets, read from the Makefile so a change there is what this suite exercises.
PRESET="$(sed -n '/^run:/,/^$/p' Makefile | grep -o 'RESTACT_CORS_ALLOW_ORIGIN=[^ ]*' | head -1 | cut -d= -f2-)"
if [ "$PRESET" = "$PG1,$PG2" ]; then ok "make run presets $PRESET"; else bad "make run presets '$PRESET', wanted $PG1,$PG2"; PRESET="$PG1,$PG2"; fi

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-playground-cors.XXXXXX")"
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" \
    RESTACT_CORS_ALLOW_ORIGIN="$PRESET" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# hdrs <curl args>: the response head with header names lower-cased and CR stripped.
hdrs() { curl -gs -o /dev/null -D - "$@" | tr -d '\r' | awk -F: 'NF>1 && !/^HTTP/ {n=tolower($1); sub(/^[^:]*:/, ""); print n ":" $0; next} {print}'; }
header() { printf '%s\n' "$1" | awk -F: -v h="$2" '$1==h {sub(/^[^:]*: */, ""); print; exit}'; }
status() { printf '%s\n' "$1" | head -1 | awk '{print $2}'; }

# expose_lacks_allow <desc> <head>: Expose-Headers is present (so a renamed header cannot pass
# vacuously), lists etag, and has no allow member.
expose_lacks_allow() {
  local d="$1" head="$2" ex
  ex="$(header "$head" access-control-expose-headers | tr 'A-Z' 'a-z' | tr -d ' ')"
  if [ -z "$ex" ]; then bad "$d — no Access-Control-Expose-Headers: $head"; return; fi
  case ",$ex," in *,etag,*) ok "$d exposes etag ($ex)" ;; *) bad "$d — Expose-Headers lacks etag: $ex" ;; esac
  case ",$ex," in *,allow,*) bad "$d — Expose-Headers lists allow: $ex" ;; *) ok "$d does not expose allow" ;; esac
}

matrix() {
  local p="$1" o h
  for o in "$PG1" "$PG2"; do
    say "[$p] preflight from $o"
    h="$(hdrs -X OPTIONS -H "Origin: $o" -H 'Access-Control-Request-Method: POST' -H 'Access-Control-Request-Headers: content-type' "$B/v1/modules")"
    [ "$(header "$h" access-control-allow-origin)" = "$o" ] && ok "[$p] preflight admitted for $o" || bad "[$p] preflight not admitted for $o: $h"
    case "$(header "$h" access-control-allow-methods)" in *POST*) ok "[$p] preflight allows POST" ;; *) bad "[$p] preflight does not allow POST: $h" ;; esac
    case "$(header "$h" access-control-allow-headers | tr 'A-Z' 'a-z')" in *content-type*) ok "[$p] preflight allows content-type" ;; *) bad "[$p] preflight does not allow content-type: $h" ;; esac
  done

  say "[$p] deploy and invoke from $PG1"
  local xo=(-H "Origin: $PG1" -H 'Sec-Fetch-Site: cross-site')
  h="$(hdrs "${xo[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "playground-ok"; }' "$B/v1/modules?verb=pg:hello&kind=function&lang=text/javascript&$WALL")"
  [ "$(status "$h")" = 201 ] && ok "[$p] cross-origin deploy of a function -> 201" || bad "[$p] cross-origin deploy of a function: $h"
  [ "$(header "$h" access-control-allow-origin)" = "$PG1" ] && ok "[$p] the deploy answer carries the origin" || bad "[$p] the deploy answer lacks Access-Control-Allow-Origin: $h"
  code "[$p] cross-origin deploy of an action -> 201" 201 "${xo[@]}" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ obj.setAt("witness/"+i, "saw", "1"); return "acted"; }' \
    "$B/v1/modules?verb=pg/%7Bid%7D:poke&kind=action&lang=text/javascript&$WALL"
  h="$(hdrs "${xo[@]}" "$B/v1/pg:hello")"
  [ "$(status "$h")" = 200 ] && ok "[$p] cross-origin function invoke -> 200" || bad "[$p] cross-origin function invoke: $h"
  [ "$(header "$h" access-control-allow-origin)" = "$PG1" ] && ok "[$p] the invoke answer carries the origin" || bad "[$p] the invoke answer lacks Access-Control-Allow-Origin: $h"
  expose_lacks_allow "[$p] invoke answer" "$h"
  case "$(curl -gs "${xo[@]}" "$B/v1/pg:hello")" in *playground-ok*) ok "[$p] the invoke ran the deployed verb" ;; *) bad "[$p] the invoke did not return the verb's output" ;; esac
  code "[$p] cross-origin action invoke -> 200" 200 "${xo[@]}" -X POST -H 'Content-Type: application/json' --data 'good' "$B/v1/pg/a:poke"
  code "[$p] the listed origin's action left its witness" 200 "$B/v1/witness/good"

  say "[$p] an unlisted origin"
  local bo=(-H "Origin: $OTHER" -H 'Sec-Fetch-Site: cross-site')
  code "[$p] unlisted origin POST -> 403" 403 "${bo[@]}" -X POST -H 'Content-Type: application/json' --data 'bad' "$B/v1/pg/a:poke"
  code "[$p] the refused POST left no witness" 404 "$B/v1/witness/bad"
  code "[$p] unlisted origin deploy -> 403" 403 "${bo[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "x"; }' "$B/v1/modules?verb=pg:evil&kind=function&lang=text/javascript&$WALL"
  code "[$p] the refused deploy left no verb" 404 "$B/v1/pg:evil"
  h="$(hdrs -X OPTIONS -H "Origin: $OTHER" -H 'Access-Control-Request-Method: POST' "$B/v1/modules")"
  [ -z "$(header "$h" access-control-allow-origin)" ] && ok "[$p] an unlisted origin's preflight is not admitted" || bad "[$p] an unlisted origin's preflight carries Access-Control-Allow-Origin: $h"
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
[ -f "$JS_RUNNER" ] || { [ "${RESTACT_REQUIRE_JS:-0}" = 1 ] && { echo "RESTACT_REQUIRE_JS=1 but the JS runner is unavailable ($JS_RUNNER)"; exit 2; }; echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0; }

say "In-process backend"
start_host || exit 1
matrix inproc
stop_host

say "Process-isolation backend"
start_host RESTACT_ISOLATION=process || exit 1
matrix isolation
stop_host

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
