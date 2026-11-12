#!/usr/bin/env bash
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# examples/http-sdk (restact-sdk with the `http` feature, ADR-0161 D24, ADR-0036) deployed with
# http=true answers 201 to POST, on both executor backends. Controls and negatives:
#   - on a host whose switch is off, the component is refused 403 disallowed-import (its import is not granted),
#     and the `http` deploy parameter is refused 400 invalid-input (it is not registered);
#   - with the switch on, a deploy that omits http=true is refused (the verb imports the setters).
#
# GUARD. A host refuses any component importing `request`/`response` with 403 disallowed-import
# whether or not RESTACT_VERB_HTTP_HANDLERS is on (host/src/wasm_exec/deploy.rs, `is_http_import`),
# until the host grants the imports under `verb-http-handler`. While that holds, the 201 cells print
# SKIP and name the task; RESTACT_HTTP_SDK_REQUIRE=1 turns the SKIP into a failure, so the cell
# cannot stay vacuous once the grant exists. The grant's own refusal is asserted every run, so the
# guard stays tied to the exact refusal it waits on.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

WASM=examples/http-sdk/target/wasm32-wasip2/release/http_sdk.wasm
B=localhost:$RESTACT_TEST_PORT
PASS=0; FAIL=0; SKIP=0; HOST=

ok()   { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad()  { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
skip() { SKIP=$((SKIP+1)); printf '  \033[33mSKIP\033[0m %s\n' "$*"; }
DD=; run_dir_init http-sdk-test
stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port; }
cleanup() { local rc=$?; stop_host; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() { # start_host SWITCH [ENV...]
  local sw="$1"; shift
  stop_host
  DD="$(mktemp -d "$RUN_DIR/data.XXXXXX")"
  env RESTACT_VERB_HTTP_HANDLERS="$sw" RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DD" "$@" ./target/debug/restactd >"$DD/host.log" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start"; return 1
}

deploy() { # deploy VERB [EXTRA-QUERY] -> prints "<status> <body>"
  curl -gs -w ' %{http_code}' -X POST --data-binary @"$WASM" "$B/v1/modules?verb=$1&kind=action&exec=public&wall_ms=30000$2"
}

matrix() {
  local p="$1"
  start_host 0 ${ISO:+RESTACT_ISOLATION=process} || return 1
  local out; out="$(deploy hs:make '')"
  case "$out" in *' 403') ok "[$p] switch off: the component is refused 403 at deploy";; *) bad "[$p] switch off: wanted 403, got $out";; esac
  case "$out" in *disallowed-import*) ok "[$p] ... as disallowed-import";; *) bad "[$p] switch off: refusal is not disallowed-import: $out";; esac
  case "$out" in *rest-act:plugin/request*|*rest-act:plugin/response*) ok "[$p] ... naming the request/response import";; *) bad "[$p] switch off: refusal names neither request nor response: $out";; esac
  out="$(deploy hs:make '&http=true&produces=text/plain')"
  case "$out" in *"'http'"*invalid-input*' 400') ok "[$p] switch off: the http parameter is refused 400 invalid-input naming 'http'";; *) bad "[$p] switch off: http=true wanted 400 invalid-input naming 'http', got $out";; esac

  start_host 1 ${ISO:+RESTACT_ISOLATION=process} || return 1
  out="$(deploy hs:make '&http=true&produces=text/plain')"
  case "$out" in
    *disallowed-import*' 403')
      if [ "${RESTACT_HTTP_SDK_REQUIRE:-0}" = 1 ]; then
        bad "[$p] switch on: deploy still refused (the grant has not landed): $out"
      else
        skip "[$p] 201 cells wait for T16, which advertises verb-http-handler and lifts the request/response import refusal (still refused: 403 disallowed-import)"
      fi
      return 0;;
  esac
  case "$out" in *' 201') ok "[$p] switch on: deploy http=true -> 201";; *) bad "[$p] switch on: deploy wanted 201, got $out"; return 1;; esac
  local hdr; hdr="$(curl -gsi -X POST --data-binary 'x' "$B/v1/hs:make")"
  case "$hdr" in HTTP/*' 201'*) ok "[$p] POST hs:make answers 201";; *) bad "[$p] POST hs:make wanted 201, got: $(echo "$hdr" | head -1)";; esac

  # Negative: the verb imports the setters, so a deploy that does not declare http=true must not run it.
  out="$(deploy hs:plain '')"
  case "$out" in *"'http'"*invalid-input*' 400') ok "[$p] a deploy without http=true is refused 400 invalid-input naming http";; *) bad "[$p] a deploy without http=true: wanted 400 invalid-input naming http, got $out";; esac
  hdr="$(curl -gsi -X POST --data-binary 'x' "$B/v1/hs:plain")"
  case "$hdr" in HTTP/*' 201'*) bad "[$p] undeclared hs:plain answered 201";; *) ok "[$p] undeclared hs:plain does not answer 201";; esac
}

echo "==> build host + examples/http-sdk"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
if [ ! -d examples/http-sdk ]; then echo "FAIL examples/http-sdk does not exist"; exit 1; fi
build_guest sdk http-sdk || { echo "FAIL examples/http-sdk does not build"; exit 1; }
[ -f "$WASM" ] || { echo "FAIL no component at $WASM"; exit 1; }

ISO= matrix "in-proc"
ISO=1 matrix "iso"
echo; echo "PASS=$PASS FAIL=$FAIL SKIP=$SKIP"
[ "$FAIL" -eq 0 ]
