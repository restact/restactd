#!/usr/bin/env bash
# REST:ACT Phase 1 spike — adversarial exit-criteria smoke test.
#
# Builds the host + example guests, starts the host, and asserts the security
# spine contains hostile input. Exits non-zero if any check fails.
#
# Run from the repo root:  ./scripts/spike-smoke.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
NET=examples/netizen/target/wasm32-wasip2/release/netizen.wasm
WC=examples/word-count/target/wasm32-wasip1/release/word_count.wasm
SUM=examples/summarize/target/wasm32-wasip1/release/summarize.wasm
PASS=0
FAIL=0
# RESTACT_REQUIRE_JS=1 (set in CI) turns a missing/unbuildable JS runner from a
# silent skip into a hard failure, so the untrusted-JS TCB can't ship untested.
REQUIRE_JS="${RESTACT_REQUIRE_JS:-0}"
# RESTACT_REQUIRE_PY=1 (set in CI) does the same for the Python (monty) runner.
REQUIRE_PY="${RESTACT_REQUIRE_PY:-0}"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
# skip_or_fail <reason>: skip when the JS runner is absent, UNLESS REQUIRE_JS=1.
skip_or_fail() {
  if [ "$REQUIRE_JS" = 1 ]; then bad "JS required but unavailable: $1"; else echo "  (skip) $1"; fi
}
# skip_or_fail_py <reason>: same, for the Python runner / REQUIRE_PY=1.
skip_or_fail_py() {
  if [ "$REQUIRE_PY" = 1 ]; then bad "Python required but unavailable: $1"; else echo "  (skip) $1"; fi
}

# check_body <desc> <expected-substring> <curl-args...>
check_body() {
  local desc="$1" want="$2"; shift 2
  # -g (globoff): keep curl from glob-expanding the `{id}` in bound-verb routes.
  local got; got="$(curl -gs "$@")"
  case "$got" in
    *"$want"*) ok "$desc (got: $got)" ;;
    *)         bad "$desc — wanted '*$want*', got '$got'" ;;
  esac
}

# check_nbody <desc> <forbidden-substring> <curl-args...>
check_nbody() {
  local desc="$1" nope="$2"; shift 2
  local got; got="$(curl -gs "$@")"
  case "$got" in
    *"$nope"*) bad "$desc — '$nope' unexpectedly present in '$got'" ;;
    *)         ok "$desc" ;;
  esac
}

# check_code <desc> <expected-code> <curl-args...>
check_code() {
  local desc="$1" want="$2"; shift 2
  local code; code="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"
  if [ "$code" = "$want" ]; then ok "$desc (HTTP $code)"; else bad "$desc — wanted HTTP $want, got $code"; fi
}

# check_header <desc> <substring> <curl-args...> — asserts a response header
# (dumped with -D -) contains <substring>.
check_header() {
  local desc="$1" want="$2"; shift 2
  local hdrs; hdrs="$(curl -gs -o /dev/null -D - "$@")"
  case "$hdrs" in
    *"$want"*) ok "$desc" ;;
    *)         bad "$desc — headers lacked '$want'" ;;
  esac
}

# check_code_any <desc> <code1|code2|...> <curl-args...> — passes if the status
# is ANY of the pipe-separated codes (used where >1 outcome is correct, e.g. a
# runaway script may trip the fuel cap (429) OR the wall-clock deadline (504)).
check_code_any() {
  local desc="$1" want="$2"; shift 2
  local code; code="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"
  case "|$want|" in
    *"|$code|"*) ok "$desc (HTTP $code)" ;;
    *)           bad "$desc — wanted one of [$want], got $code" ;;
  esac
}

# check_json <desc> <python-bool-expr over `d`> <url> — MIN-14: scope an assertion to
# a SPECIFIC field of a JSON document instead of a whole-document substring (which can
# false-pass on unrelated content). Skips (passes) where python3 is unavailable.
check_json() {
  local desc="$1" expr="$2" url="$3"
  command -v python3 >/dev/null 2>&1 || { ok "$desc (skipped: no python3)"; return; }
  if curl -gs "$url" | python3 -c "import sys,json; d=json.load(sys.stdin); sys.exit(0 if ($expr) else 1)" 2>/dev/null; then
    ok "$desc"
  else
    bad "$desc — assertion failed: $expr"
  fi
}

say "Building host + guests"
# RESTACT_SKIP_BUILD lets a coverage harness pre-build ONE instrumented host binary and
# have this suite reuse it (scripts/coverage-functional.sh) instead of rebuilding — a
# rebuild here would replace the instrumented binary. The example/runner builds below are
# left intact so the JS/Python checks still run.
. ./scripts/lib/test-host.sh   # cwd is the repo root here (cd above)
test_host_seed_default
. ./scripts/lib/run-dir.sh
if [ -z "${RESTACT_SKIP_BUILD:-}" ]; then
  cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
fi
build_guest component demo || { echo "demo build failed"; exit 2; }
build_guest component netizen --target wasm32-wasip2 || { echo "netizen build failed"; exit 2; }
build_guest component word-count || { echo "word-count build failed"; exit 2; }
build_guest component summarize || { echo "summarize build failed"; exit 2; }
build_guest component obj-probe || { echo "obj-probe build failed"; exit 2; }
build_guest sdk obj-probe-sdk || { echo "obj-probe-sdk build failed"; exit 2; }
build_guest component identity-probe || { echo "identity-probe build failed"; exit 2; }
build_guest component http-probe || { echo "http-probe build failed"; exit 2; }
build_guest component render-html || { echo "render-html build failed"; exit 2; }
build_guest component render-pdf || { echo "render-pdf build failed"; exit 2; }
# The shared JavaScript runtime (ADR-0024); if it can't build, the JS checks SKIP.
if guests_prebuilt; then require_guest examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm || exit 2
elif ! ./scripts/build-js-runner.sh >/dev/null 2>&1; then
  [ "$REQUIRE_JS" = 1 ] && { echo "js-runner build failed and RESTACT_REQUIRE_JS=1"; exit 2; }
  echo "  (warn) js-runner build failed; JavaScript checks will skip"
fi
# The shared Python runtime (ADR-0025); if it can't build, the Python checks SKIP.
if guests_prebuilt; then require_guest examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm || exit 2
elif ! ./scripts/build-py-runner.sh >/dev/null 2>&1; then
  [ "$REQUIRE_PY" = 1 ] && { echo "py-runner build failed and RESTACT_REQUIRE_PY=1"; exit 2; }
  echo "  (warn) py-runner build failed; Python checks will skip"
fi

say "Starting host"
# Defensive: a leftover restactd on the suite's port (from an interrupted prior run) would
# taint this run's assertions. Kill only a restactd LISTENING on RESTACT_TEST_PORT (restact#300);
# anything else holding the port is a hard preflight failure.
test_host_kill_port
test_host_preflight
# The delegation section's second host binds RESTACT_TEST_PORT+1 (or RESTACT_SPIKE_DELEG_PORT);
# check that port now too, so a foreign holder fails the run here rather than minutes in (restact#596).
DPORT="${RESTACT_SPIKE_DELEG_PORT:-$((RESTACT_TEST_PORT + 1))}"
DPORT_KNOB=RESTACT_TEST_PORT; [ -n "${RESTACT_SPIKE_DELEG_PORT:-}" ] && DPORT_KNOB=RESTACT_SPIKE_DELEG_PORT
test_host_kill_port "$DPORT"
test_host_preflight "$DPORT" 'restactd*' "$DPORT_KNOB"
# The HTTP-verbs section's host binds RESTACT_TEST_PORT+2 (or RESTACT_SPIKE_HTTP_PORT).
HPORT="${RESTACT_SPIKE_HTTP_PORT:-$((RESTACT_TEST_PORT + 2))}"
HPORT_KNOB=RESTACT_TEST_PORT; [ -n "${RESTACT_SPIKE_HTTP_PORT:-}" ] && HPORT_KNOB=RESTACT_SPIKE_HTTP_PORT
test_host_kill_port "$HPORT"
test_host_preflight "$HPORT" 'restactd*' "$HPORT_KNOB"
# Every per-run file lives in one private directory, so concurrent runs never share one.
run_dir_init spike; LOG="$RUN_DIR/host.log"
# RESTACT_OPENAPI_SPEC (ADR-0055): merges the sample library base document into
# /openapi.json alongside the live generated parts — exercised below.
RESTACT_OPENAPI_SPEC=openapi/examples/library.openapi.yaml \
  ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
# SIGTERM (graceful) on exit, then WAIT for the host to finish draining and writing its profraw, so the log
# is closed and an instrumented binary's coverage counters are flushed (a not-waited or SIGKILL'd host leaves
# a 0-byte profraw).
spike_cleanup() { local rc=$?; [ -n "${GC_PROBE:-}" ] && rm -f "$GC_PROBE"; [ -n "${EXTERNREF_PROBE:-}" ] && rm -f "$EXTERNREF_PROBE"; kill $HOST 2>/dev/null; [ -n "${DHOST:-}" ] && kill "$DHOST" 2>/dev/null; [ -n "${HHOST:-}" ] && kill "$HHOST" 2>/dev/null; wait $HOST 2>/dev/null; run_dir_finish "$rc"; }
trap spike_cleanup EXIT
# Generous window: a cold CI runner AOT-compiles the JS runner AND the larger
# (~3.5 MB) monty Python runner (+ examples + docs renderer) at bootstrap before
# binding — sub-second locally but minutes cold on a debug host. The poll breaks
# the instant healthz responds, so the ceiling only bounds a genuinely stuck host.
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
if ! curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1; then
  echo "host did not start within 300s; log follows:"; cat "$LOG" 2>/dev/null; exit 2
fi

B=localhost:$RESTACT_TEST_PORT

# secondary_env NAME : set SECONDARY_ENV to what a second host needs beside the primary one. A data directory serves one
# host (ADR-0125 D1), so when the suite runs with RESTACT_DATA_DIR each further host gets its own.
secondary_env() {
  SECONDARY_ENV=()
  if [ -n "${RESTACT_DATA_DIR:-}" ]; then SECONDARY_ENV=(RESTACT_DATA_DIR="$RUN_DIR/$1-data"); fi
}

# restact#478: --version prints one build line and exits 0 without booting; the host prints the
# identical line first on stdout (the log merges stderr, whose `telemetry:` line precedes it).
VER_RC=0; VER_LINE=$(./target/debug/restactd --version 2>/dev/null) || VER_RC=$?
case "$VER_LINE" in
  "restactd dev commit="[0-9a-f]*" target="*) [ "$VER_RC" = 0 ] && ok "restactd --version exits 0 with a build line ($VER_LINE)" || bad "restactd --version exit $VER_RC" ;;
  *) bad "restactd --version printed no 'restactd dev commit=<hex> target=' build line (rc=$VER_RC, got '$VER_LINE')" ;;
esac
BOOT1=$(sed -n 1p "$LOG"); BOOT2=$(sed -n 2p "$LOG")
case "$BOOT1" in
  "telemetry:"*) if [ -n "$VER_LINE" ] && [ "$BOOT2" = "$VER_LINE" ]; then
      ok "boot log: telemetry line, then the --version line"
    else
      bad "boot log line 2 should equal the --version line '$VER_LINE', got '$BOOT2'"
    fi ;;
  *) bad "boot log line 1 should start with 'telemetry:', got '$BOOT1'" ;;
esac
WALL=wall_ms=30000   # incidental deploys; slow:op keeps its own 500 ms and the js/py loop probes the 2 s default, which they assert (restact#342)
# MOD-T8: the JSON content-type header used across the data-plane/object sections.
# Set unconditionally (under `set -u`) — it was previously assigned ONLY inside the
# JS/Python runner-gated blocks, so a fresh checkout without either runner aborted
# with "JA: unbound variable" before the ~150 later assertions could run.
JA='Content-Type: application/json'
say "Core invocation"
check_body "health"                 "ok"   "$B/healthz"
# NOTE: the spike matches exact routes (no `{id}` patterns yet), so we use a
# registered route. Bound-verb pattern matching + GET-functions are Phase 4.
check_body "word count == 4"        "4"    -X POST --data-binary 'count w x y z' "$B/act/demo:run"
check_body "echo round-trip"        "ok"   -X POST --data-binary 'echo ok' "$B/act/demo:run"

say "Sandbox + resource limits"
check_code "memory bomb denied"     507    -X POST --data-binary 'grow 100'  "$B/act/demo:run"
check_code "infinite loop (fuel)"   429    -X POST --data-binary 'loop'      "$B/act/demo:run"

say "URL grammar / routing"
# A bare path (no `:verb`) is the object data plane (the noun; ADR-0023): it
# supports GET (read) / PUT (write), so POST -> 405, and reading an object with
# no stored data -> 404.
check_code "bare path POST -> 405"  405    -X POST --data-binary x "$B/act/nocolon"
check_code "bare path GET (no data) -> 404" 404 -X GET "$B/act/nocolon"
check_code "unknown verb"           404    -X POST --data-binary x "$B/act/no:such"
# restactd#737 (ADR-0138): a route that resolves to no verb answers the distinct code, for every
# method and shape; the stored-data path of the same name stays a plain not-found.
check_body "unknown verb POST: restact_code verb-not-deployed" '"restact_code":"verb-not-deployed"' -X POST --data-binary x "$B/act/no:such"
check_body "unknown verb GET: restact_code verb-not-deployed"  '"restact_code":"verb-not-deployed"' -X GET "$B/act/no/deep/x:such"
check_body "unknown unnamed-object verb: restact_code verb-not-deployed" '"restact_code":"verb-not-deployed"' -X POST --data-binary x "$B/act/:nosuchroot"
check_nbody "bare path GET (no data) is not-found, not verb-not-deployed" 'verb-not-deployed' -X GET "$B/act/nocolon"
check_body "discovery advertises verb-not-deployed" '"verb-not-deployed"' "$B/.well-known/restact"
# restact#245: a method-mismatch 405 carries an Allow equal to what OPTIONS lists (RFC 9110 15.5.6).
_allow_of() { curl -gs -o /dev/null -D - "$@" | awk 'tolower($1)=="allow:"{sub(/^[^:]*: */,""); gsub(/\r/,""); print}'; }
_ALLOW405="$(_allow_of -X POST --data-binary x "$B/act/nocolon")"
_ALLOWOPT="$(_allow_of -X OPTIONS "$B/act/nocolon")"
if [ -n "$_ALLOW405" ] && [ "$_ALLOW405" = "$_ALLOWOPT" ]; then ok "bare path 405 Allow matches OPTIONS ($_ALLOW405)"; else bad "bare path 405 Allow '$_ALLOW405' != OPTIONS '$_ALLOWOPT'"; fi
# restact#182: If-None-Match: * on an object PUT is create-only (first 201, then 412, object unchanged).
check_code "create-only PUT on an absent object -> 201" 201 -X PUT -H 'Content-Type: application/json' -H 'If-None-Match: *' --data '{"v":"first"}' "$B/act/co182/smoke"
check_code "create-only PUT on an existing object -> 412" 412 -X PUT -H 'Content-Type: application/json' -H 'If-None-Match: *' --data '{"v":"second"}' "$B/act/co182/smoke"
check_nbody "refused create-only PUT left the object unchanged" "second" "$B/act/co182/smoke"
check_code "forged Host refused (ADR-0117)" 403 -H 'Host: evil.example' "$B/act"
# restactd#2251: the API root is /act alone; the old root /v1 is an unrouted path, answered like /nope.
check_code "control: GET /act is served" 200 "$B/act"
check_code "control: an unrouted path is 404" 404 "$B/nope/x"
for _old in "GET|/v1" "GET|/v1/modules" "GET|/v1/anything" "POST|/v1/x:y" "GET|/v1/schedules" "GET|/v1/subscriptions" "POST|/v1/tokens/sub"; do
  _m="${_old%%|*}"; _p="${_old#*|}"; _ctl="/nope${_p#/v1}"
  _want="$(curl -gs -X "$_m" -o - -w ' HTTP %{http_code} %{content_type}' "$B$_ctl" | sed "s#$_ctl#<path>#g")"
  _got="$(curl -gs -X "$_m" -o - -w ' HTTP %{http_code} %{content_type}' "$B$_p" | sed "s#$_p#<path>#g")"
  if [ "$_got" = "$_want" ] && case "$_got" in *"HTTP 404"*) true;; *) false;; esac; then ok "old root: $_m $_p answers like an unrouted path (404)"; else bad "old root: $_m $_p got '$_got', unrouted path gives '$_want'"; fi
done

say "Upload pipeline (untrusted code)"
check_code "upload demo -> text:wc" 201    -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=text:wc&kind=action&$WALL"
check_body "uploaded verb runs"     "5"    -X POST --data-binary 'count a b c d e' "$B/act/text:wc"
# ADR-0060 regression guard: on an anonymous-open host, re-deploying an already
# registered route as the SAME (anonymous) caller stays unchanged — anonymous
# matches the existing registration's owner, so redeploy succeeds and `exec=`
# is honored exactly as a fresh deploy.
check_code "re-upload text:wc (anonymous redeploy unchanged)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=text:wc&kind=action&exec=owner&$WALL"
check_body "re-uploaded verb still runs (anon owner-execute)" "5" -X POST --data-binary 'count a b c d e' "$B/act/text:wc"
# restactd#577: the registration routes (ADR-0045) take Allow from one list: OPTIONS answers 204, a
# method-mismatch 405 carries the same string, and HEAD behaves as GET (200 empty / 404).
_REGJ='Content-Type: application/json'
check_code "reg topic PUT (setup for #577)" 201 -X PUT -H "$_REGJ" --data '{"v":1}' "$B/act/reg577topic"
_SCHED="$(curl -gs -X POST -H "$_REGJ" --data '{"target":"text:wc","intervalSeconds":3600}' "$B/act/schedules")"
_SCHED_ID="$(printf '%s' "$_SCHED" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
_SUB="$(curl -gs -X POST -H "$_REGJ" --data '{"topic":"reg577topic","target":"text:wc"}' "$B/act/subscriptions")"
_SUB_ID="$(printf '%s' "$_SUB" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[ -n "$_SCHED_ID" ] && ok "#577 setup: schedule registered ($_SCHED_ID)" || bad "#577 setup: schedule not registered: $_SCHED"
[ -n "$_SUB_ID" ] && ok "#577 setup: subscription registered ($_SUB_ID)" || bad "#577 setup: subscription not registered: $_SUB"
for _R in "schedules::$_SCHED_ID" "subscriptions::$_SUB_ID"; do
  _KIND="${_R%%::*}"; _RID="${_R##*::}"
  for _P in "/act/$_KIND" "/act/$_KIND/$_RID"; do
    check_code "#577 OPTIONS $_P -> 204" 204 -X OPTIONS "$B$_P"
    _AO="$(_allow_of -X OPTIONS "$B$_P")"
    for _M in PUT PATCH; do
      _A4="$(_allow_of -X $_M --data-binary x "$B$_P")"
      check_code "#577 $_M $_P -> 405" 405 -X $_M --data-binary x "$B$_P"
      if [ -n "$_AO" ] && [ "$_A4" = "$_AO" ]; then ok "#577 $_M $_P 405 Allow matches OPTIONS ($_AO)"; else bad "#577 $_M $_P 405 Allow '$_A4' != OPTIONS '$_AO'"; fi
    done
    _AF="$(_allow_of -X FOO "$B$_P")"
    check_code "#577 FOO $_P -> 405" 405 -X FOO "$B$_P"
    if [ "$_AF" = "$_AO" ]; then ok "#577 FOO $_P 405 Allow matches OPTIONS"; else bad "#577 FOO $_P 405 Allow '$_AF' != OPTIONS '$_AO'"; fi
    # axum's own 405 Allow omits OPTIONS, so this check keeps the equality above from passing vacuously.
    case "$_AO" in *HEAD*OPTIONS*|*OPTIONS*HEAD*) ok "#577 $_P Allow lists HEAD and OPTIONS ($_AO)";; *) bad "#577 $_P Allow lacks HEAD/OPTIONS ('$_AO')";; esac
  done
  check_code "#577 HEAD /act/$_KIND -> 200" 200 -I "$B/act/$_KIND"
  check_code "#577 HEAD /act/$_KIND/<owned id> -> 200" 200 -I "$B/act/$_KIND/$_RID"
  check_code "#577 HEAD /act/$_KIND/<missing id> -> 404" 404 -I "$B/act/$_KIND/no-such-id-577"
  check_code "#577 DELETE /act/$_KIND/<owned id> -> 204" 204 -X DELETE "$B/act/$_KIND/$_RID"
  check_code "#577 HEAD /act/$_KIND/<deleted id> -> 404" 404 -I "$B/act/$_KIND/$_RID"
done
# restactd#1173: the other fixed routes agree the same way (OPTIONS 204, the 405 carries the same
# Allow, listing HEAD wherever GET is served, and is a method-not-allowed problem). The grants and
# exchange routes mount only with delegation live, so they are checked on the delegation host below.
_NORM() { printf '%s' "$1" | tr -d ' ' | tr ',' '\n' | sort | tr '\n' ','; }
# _check_1173 BASE PATH WANT-SET [no-store]
_check_1173() {
  local _B="$1" _P="$2" _WANT="$3" _NS="${4:-}" _AO _A4 _BODY _M _CC
  check_code "#1173 OPTIONS $_P -> 204" 204 -X OPTIONS "$_B$_P"
  _AO="$(_allow_of -X OPTIONS "$_B$_P")"
  if [ "$(_NORM "$_AO")" = "$(_NORM "$_WANT")" ] && case "$_AO" in *", "*|"OPTIONS") true;; *) false;; esac; then ok "#1173 OPTIONS $_P Allow ($_AO)"; else bad "#1173 OPTIONS $_P Allow '$_AO' != set '$_WANT' joined \", \""; fi
  if [ -n "$_NS" ]; then
    _CC="$(curl -gs -o /dev/null -D - -X OPTIONS "$_B$_P" | tr -d '\r' | awk 'tolower($1)=="cache-control:"{print}')"
    case "$_CC" in *no-store*) ok "#1173 OPTIONS $_P is no-store";; *) bad "#1173 OPTIONS $_P lacks no-store ('$_CC')";; esac
  fi
  for _M in PUT FOO; do
    check_code "#1173 $_M $_P -> 405" 405 -X $_M "$_B$_P"
    _A4="$(_allow_of -X $_M "$_B$_P")"
    if [ -n "$_AO" ] && [ "$_A4" = "$_AO" ]; then ok "#1173 $_M $_P 405 Allow matches OPTIONS"; else bad "#1173 $_M $_P 405 Allow '$_A4' != OPTIONS '$_AO'"; fi
    _BODY="$(curl -gs -X $_M "$_B$_P")"
    case "$_BODY" in *method-not-allowed*) ok "#1173 $_M $_P 405 body is method-not-allowed";; *) bad "#1173 $_M $_P 405 body lacks method-not-allowed: '$_BODY'";; esac
    if [ -n "$_NS" ]; then
      _CC="$(curl -gs -o /dev/null -D - -X $_M "$_B$_P" | tr -d '\r' | awk 'tolower($1)=="cache-control:"{print}')"
      case "$_CC" in *no-store*) ok "#1173 $_M $_P 405 is no-store";; *) bad "#1173 $_M $_P 405 lacks no-store ('$_CC')";; esac
    fi
  done
}
for _E in "/act::GET, HEAD, OPTIONS" "/act/modules::POST, OPTIONS" "/operations::GET, HEAD, OPTIONS" \
          "/operations/no-such-op::GET, HEAD, DELETE, OPTIONS" "/act/tokens/sub::POST, OPTIONS" \
          "/.well-known/restact::GET, HEAD, OPTIONS" "/openapi.json::GET, HEAD, OPTIONS" \
          "/healthz::GET, HEAD, OPTIONS" "/readyz::GET, HEAD, OPTIONS"; do
  _check_1173 "$B" "${_E%%::*}" "${_E##*::}"
done
# ADR-0108 (Task 7): D2 strict exec; D5/D13 tokens. The born policy itself is
# unobservable on this anonymous-open host (D6), so only the observable parts.
check_code "exec=bogus refused (ADR-0108 D2)" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bp:bogus&kind=action&exec=bogus&$WALL"
check_code "empty exec refused (ADR-0108 D2)" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bp:empty&kind=action&exec=&$WALL"
check_code "exec=public upload (ADR-0108 D2)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bp:pub&kind=action&exec=public&$WALL"
check_body "exec=public verb runs (anonymous-open)" "5" -X POST --data-binary 'count a b c d e' "$B/act/bp:pub"
check_code "fresh upload without exec (ADR-0108 D1)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bp:fresh&kind=action&$WALL"
check_body "born-private verb still runs on an anonymous-open host (D6)" "5" -X POST --data-binary 'count a b c d e' "$B/act/bp:fresh"
check_body "discovery advertises verb-private-default" "verb-private-default" "$B/.well-known/restact"
check_body "discovery advertises verb-reference-deployment" "verb-reference-deployment" "$B/.well-known/restact"
check_code "create-only on existing route -> 412 (ADR-0108 D10)" 412 -X POST -H 'If-None-Match: *' -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bp:pub&kind=action&$WALL"
check_code "a stale deployment tag on POST /act/modules -> 412 (ADR-0108 D15)" 412 -X POST -H 'If-Match: "x"' -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bp:pub&kind=action&$WALL"
check_code "If-Match together with If-None-Match on POST /act/modules -> 400 (ADR-0108 D15)" 400 -X POST -H 'If-Match: "x"' -H 'If-None-Match: *' -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bp:pub&kind=action&$WALL"
# restact#1153: an unrecognised deploy parameter is refused 400 invalid-input naming it, and nothing is deployed.
UNK_BODY="$(curl -gs -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" -w '\n%{http_code}' "$B/act/modules?verb=sp1153:unk&kind=action&frobnicate=1&$WALL")"
case "$UNK_BODY" in *$'\n'400) ok "unknown deploy parameter -> 400 (restact#1153)";; *) bad "unknown deploy parameter wanted 400, got: $UNK_BODY";; esac
case "$UNK_BODY" in *invalid-input*) ok "unknown deploy parameter problem type is invalid-input";; *) bad "unknown deploy parameter wanted invalid-input, got: $UNK_BODY";; esac
case "$UNK_BODY" in *frobnicate*) ok "unknown deploy parameter detail names it";; *) bad "unknown deploy parameter detail must name frobnicate, got: $UNK_BODY";; esac
case "$UNK_BODY" in *'"parameter":"frobnicate"'*) ok "unknown deploy parameter is named in errors[].source.parameter";; *) bad "unknown deploy parameter wanted errors[].source.parameter frobnicate, got: $UNK_BODY";; esac
check_code "the refused deploy left nothing deployed" 404 "$B/act/sp1153:unk/meta"
check_code "a misspelt known deploy parameter (run_as) -> 400 (restact#1153)" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sp1153:typo&kind=action&run_as=owner&$WALL"
check_code "the misspelt-parameter deploy left nothing deployed" 404 "$B/act/sp1153:typo/meta"
check_body "a misspelt kind is refused, naming the parameter" '"parameter":"kind"' -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sp1153:kind&kind=functoin&$WALL"
check_code "a misspelt kind -> 400" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sp1153:kind&kind=functoin&$WALL"
check_code "the misspelt-kind deploy left nothing deployed" 404 "$B/act/sp1153:kind/meta"
# ADR-0108 D8-D12 (Task 7c): conditional verb management.
check_body "discovery advertises verb-conditional-requests (ADR-0108 D12)" "verb-conditional-requests" "$B/.well-known/restact"
check_header "GET policy carries ETag (ADR-0108 D8)" "etag" "$B/act/bp:pub/policy"
check_header "GET props carries ETag (ADR-0108 D8)" "etag" "$B/act/bp:pub/props"
POL_ETAG="$(curl -gs -o /dev/null -D - "$B/act/bp:pub/policy" | awk 'tolower($1)=="etag:"{print $2}' | tr -d '\r')"
check_code "stale If-Match on PUT policy -> 412 (ADR-0108 D9)" 412 -X PUT -H 'Content-Type: application/json' -H 'If-Match: "stale"' --data '{"execute":"public"}' "$B/act/bp:pub/policy"
check_code "current If-Match on PUT policy -> 204 (ADR-0108 D9)" 204 -X PUT -H 'Content-Type: application/json' -H "If-Match: $POL_ETAG" --data '{"execute":"public"}' "$B/act/bp:pub/policy"
check_code "stale If-Match on PUT props -> 412 (ADR-0108 D9)" 412 -X PUT -H 'Content-Type: application/json' -H 'If-Match: "stale"' --data '{"dataProperties":[]}' "$B/act/bp:pub/props"
# A well-formed rollback body (the head's own sha256), so this checks the precondition,
# not the order in which a host evaluates it against body validation.
HEAD_SHA="$(curl -gs -o /dev/null -D - "$B/act/bp:pub/code" | awk 'tolower($1)=="etag:"{print $2}' | tr -d '\r"')"
check_code "stale If-Match on rollback -> 412 (ADR-0108 D9)" 412 -X POST -H 'Content-Type: application/json' -H 'If-Match: "stale"' --data "{\"sha256\":\"$HEAD_SHA\"}" "$B/act/bp:pub/rollback"
check_code "stale If-Match on DELETE code -> 412 (ADR-0108 D9)" 412 -X DELETE -H 'If-Match: "stale"' "$B/act/bp:pub/code"
check_code "verb survives a refused conditional DELETE" 200 "$B/act/bp:pub/code"
check_code "create-only on a fresh route -> 201 (ADR-0108 D10)" 201 -X POST -H 'If-None-Match: *' -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bp:once&kind=action&$WALL"
check_code "create-only again -> 412 (ADR-0108 D10)" 412 -X POST -H 'If-None-Match: *' -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bp:once&kind=action&$WALL"
check_code "other If-None-Match on POST /act/modules -> 400 (ADR-0108 D10)" 400 -X POST -H 'If-None-Match: "x"' -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bp:once&kind=action&$WALL"
check_code "wasi:sockets rejected"  403    -X POST -H 'Content-Type: application/wasm' --data-binary @"$NET"  "$B/act/modules?verb=evil:net&kind=action&$WALL"
# ADR-0082: the accepted wasm proposal surface is PINNED: a component whose core module uses
# the gc proposal (default-on in wasmtime 47+) is refused as invalid-component, like any
# malformed upload. The probe is a complete verb (it exports `invoke`) whose only fault is an
# extra core module declaring a struct type, a construct only the gc proposal gates (it is not
# a reference-type refusal like externref); without `invoke` it would be refused for the
# missing export, a vacuous pass. Wat-compiled, embedded base64 so the check needs no toolchain.
GC_PROBE="$(mktemp "${TMPDIR:-/tmp}/spike-smoke.XXXXXX")"
printf '%s' "AGFzbQ0AAQABDwBhc20BAAAAAQUBXwF/AAFaAGFzbQEAAAABDwJgBH9/f38Bf2ACf38BfwMDAgABBQMBAAEHHQMGbWVtb3J5AgAHcmVhbGxvYwAABmludm9rZQABCgsCBABBAAsEAEEACwAJBG5hbWUAAgFtAgQBAAEABxIBcgIEY29kZXMHbWVzc2FnZXMLFgEAEGludm9jYXRpb24tZXJyb3IDAAAHFQRwfXB9agEDAQFAAQVpbnB1dAIABAYjAwAAAQAGaW52b2tlAAIBAAZtZW1vcnkAAAEAB3JlYWxsb2MICgEAAAACAwAEAQULDAEABmludm9rZQEAAAAxDmNvbXBvbmVudC1uYW1lAQYAEQEBAW0BBgASAQABaQEQAwMABGVycjABA2VycgUBZg==" | base64 -d > "$GC_PROBE"
check_code "gc-proposal upload rejected (ADR-0082)" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$GC_PROBE" "$B/act/modules?verb=evil:gc&kind=action&$WALL"
check_body "gc-proposal rejection is invalid-component" "invalid-component" -X POST -H 'Content-Type: application/wasm' --data-binary @"$GC_PROBE" "$B/act/modules?verb=evil:gc&kind=action&$WALL"
# The engine names the feature it refused, which a missing `invoke` export never does.
check_body "gc-proposal rejection names the gc feature" "without the gc feature" -X POST -H 'Content-Type: application/wasm' --data-binary @"$GC_PROBE" "$B/act/modules?verb=evil:gc&kind=action&$WALL"
# GC reference types are a surface of their own beside the gc proposal: a core module using
# `externref` is refused too. The probe is a complete verb (it exports `invoke`) whose only
# fault is an extra core module with `(func (result externref) unreachable)`; without `invoke`
# it would be refused for the missing export, a vacuous pass. Wat-compiled, embedded base64.
EXTERNREF_PROBE="$(mktemp "${TMPDIR:-/tmp}/spike-smoke.XXXXXX")"
printf '%s' "AGFzbQ0AAQABGgBhc20BAAAAAQUBYAABbwMCAQAKBQEDAAALAVoAYXNtAQAAAAEPAmAEf39/fwF/YAJ/fwF/AwMCAAEFAwEAAQcdAwZtZW1vcnkCAAdyZWFsbG9jAAAGaW52b2tlAAEKCwIEAEEACwQAQQALAAkEbmFtZQACAW0CBAEAAQAHEgFyAgRjb2RlcwdtZXNzYWdlcwsWAQAQaW52b2NhdGlvbi1lcnJvcgMAAAcVBHB9cH1qAQMBAUABBWlucHV0AgAEBiMDAAABAAZpbnZva2UAAgEABm1lbW9yeQAAAQAHcmVhbGxvYwgKAQAAAAIDAAQBBQsMAQAGaW52b2tlAQAAADEOY29tcG9uZW50LW5hbWUBBgARAQEBbQEGABIBAAFpARADAwAEZXJyMAEDZXJyBQFm" | base64 -d > "$EXTERNREF_PROBE"
check_code "externref upload rejected (ADR-0082)" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$EXTERNREF_PROBE" "$B/act/modules?verb=evil:externref&kind=action&$WALL"
check_body "externref rejection is invalid-component" "invalid-component" -X POST -H 'Content-Type: application/wasm' --data-binary @"$EXTERNREF_PROBE" "$B/act/modules?verb=evil:externref&kind=action&$WALL"
check_body "externref rejection names the gc-types check" "gc types are disallowed" -X POST -H 'Content-Type: application/wasm' --data-binary @"$EXTERNREF_PROBE" "$B/act/modules?verb=evil:externref&kind=action&$WALL"
# GC reference types are pinned off too: `externref` needs no proposal beyond them and would bring
# a GC heap into reach. The probe is the demo verb with one extra core module appended (a module
# section holding `(table 1 externref)`), so it is a deployable verb apart from the type and a refusal
# cannot be the missing verb export.
EXTREF_PROBE="$(mktemp "${TMPDIR:-/tmp}/spike-smoke.XXXXXX")"
{ cat "$DEMO"; printf '\x01\x0e\x00asm\x01\x00\x00\x00\x04\x04\x01\x6f\x00\x01'; } > "$EXTREF_PROBE"
check_code "externref (gc types) upload rejected" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$EXTREF_PROBE" "$B/act/modules?verb=evil:extref&kind=action&$WALL"
check_body "externref rejection is invalid-component" "invalid-component" -X POST -H 'Content-Type: application/wasm' --data-binary @"$EXTREF_PROBE" "$B/act/modules?verb=evil:extref&kind=action&$WALL"
check_body "externref rejection names gc types" "gc types are disallowed" -X POST -H 'Content-Type: application/wasm' --data-binary @"$EXTREF_PROBE" "$B/act/modules?verb=evil:extref&kind=action&$WALL"
rm -f "$EXTREF_PROBE"
# A component's import name is attacker text and reaches the refusal detail: no extern name form admits
# these characters, so the parse refuses it, and the detail a client decodes must hold no control,
# format or line-separator character while the visible word stays.
# Fixture: the binary encoding of
#   (component (import "url=<\1b[31m\u{202e}EVIL\0a>" (instance)))
# embedded base64 so the check needs no toolchain at run time.
HOSTILE_WASM="$(mktemp "${TMPDIR:-/tmp}/spike-smoke-hostile.XXXXXX")"
printf '%s' "AGFzbQ0AAQAHAwFCAAoYAQATdXJsPTwbWzMxbeKArkVWSUwKPgUA" | base64 -d > "$HOSTILE_WASM"
HOSTILE_RESP="$(curl -gs -X POST -H 'Content-Type: application/wasm' --data-binary @"$HOSTILE_WASM" -w '\n%{http_code}' "$B/act/modules?verb=evil:ansi&kind=action&$WALL")"
HOSTILE_CODE="${HOSTILE_RESP##*$'\n'}"
HOSTILE_BODY="${HOSTILE_RESP%$'\n'*}"
if [ "$HOSTILE_CODE" = 400 ]; then ok "hostile import name -> 400"; else bad "hostile import name: wanted 400, got $HOSTILE_CODE ($HOSTILE_BODY)"; fi
printf '%s' "$HOSTILE_BODY" | python3 -c "
import sys, json, unicodedata
d = json.load(sys.stdin)
detail = d.get('detail', '')
if d.get('restact_code') != 'invalid-component':
    sys.exit('restact_code is %r, not invalid-component' % d.get('restact_code'))
bad = [hex(ord(c)) for c in detail if unicodedata.category(c) in ('Cc', 'Cf', 'Zl', 'Zp') or 0xE0000 <= ord(c) <= 0xE007F]
if bad:
    sys.exit('detail keeps control/format characters %s: %r' % (bad, detail))
if 'EVIL' not in detail:
    sys.exit('detail lost the visible name: %r' % detail)
" && ok "hostile import name: the 400 detail is clean text and still names it" \
  || bad "hostile import name: the 400 detail is not clean text ($HOSTILE_BODY)"
rm -f "$HOSTILE_WASM"

say "Routing & method taxonomy (function=GET, action=POST)"
check_code "upload text:wc2 (function)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=text:wc2&kind=function&$WALL"
check_body "GET a function works"    "3"    -X GET  --data-binary 'count a b c' "$B/act/text:wc2"
check_json "anonymous-only hosts omit per-call compute" "'invocation-compute-units' not in d['service']['features']" "$B/.well-known/restact"
if curl -gfsS -D - -o /dev/null -H 'Prefer: restact-compute-units' "$B/act/text:wc2?input=count%20a" >"$RUN_DIR/compute.headers" &&
   ! grep -qi '^restact-compute-units:' "$RUN_DIR/compute.headers"; then
  ok "the anonymous caller gets no compute report"
else
  bad "the anonymous call failed or disclosed compute"
fi
# GET functions are cacheable: carry an ETag, and a matching If-None-Match -> 304 (M-perf3).
check_header "GET function carries ETag" "etag" -X GET --data-binary 'count a b c' "$B/act/text:wc2"
ETAG="$(curl -gs -o /dev/null -D - -X GET --data-binary 'count a b c' "$B/act/text:wc2" | awk 'tolower($1)=="etag:"{print $2}' | tr -d '\r')"
check_code "If-None-Match match -> 304" 304 -X GET -H "If-None-Match: $ETAG" --data-binary 'count a b c' "$B/act/text:wc2"
check_code "POST a function -> 405"  405    -X POST --data-binary 'count a b c' "$B/act/text:wc2"
check_code "GET an action  -> 405"   405    -X GET  --data-binary 'count a b c' "$B/act/text:wc"
# Query-string function input (ADR-0021): browsers can't put a body on a GET, so
# `?input=` carries it; both `?input=` and a body is refused 400 (draft, Verb invocation).
check_body "GET function reads ?input" "3" -X GET "$B/act/text:wc2?input=count%20a%20b%20c"
check_code "?input= plus a body -> 400" 400 -X GET --data-binary 'count a b' "$B/act/text:wc2?input=count%20a%20b%20c"
check_body "?input= plus a body is invalid-input" "invalid-input" -X GET --data-binary 'count a b' "$B/act/text:wc2?input=count%20a%20b%20c"
# Hook names (#1092): `on` + an ASCII uppercase letter names a hook, and a verb under such a name is
# accepted only as an ACTION (`onCreate`/`onChange`/`onDelete` are the defined hooks; `onFoo` is a hook
# name this server defines no behaviour for). `on`, `online`, `onboardUser` are ordinary names.
check_code "hook name onFoo as a function -> 400"      400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=hk1092:onFoo&kind=function&$WALL"
check_body "onFoo function refusal says action"        "action" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=hk1092:onFoo&kind=function&$WALL"
check_code "hook name onCreate as a function -> 400"   400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=hk1092:onCreate&kind=function&$WALL"
check_code "hook name onFoo as an action -> 201"       201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hk1092:onFoo&kind=action&$WALL"
check_code "online as a function -> 201"               201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=hk1092:online&kind=function&$WALL"
check_code "onboardUser as a function -> 201"          201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=hk1092:onboardUser&kind=function&$WALL"
check_code "on as a function -> 201"                   201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=hk1092:on&kind=function&$WALL"
# Bound-verb {id} pattern matching: docs/{id}:wc matches docs/42:wc.
check_code "upload docs/{id}:wc (fn)" 201   -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=docs/{id}:wc&kind=function&$WALL"
check_body "bound-verb {id} match"   "bound-ok" -X GET --data-binary 'echo bound-ok' "$B/act/docs/42:wc"
# Ancestor resolution: ping defined on `docs`, invoked on `docs/42`.
check_code "upload docs:ping (fn)"   201    -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=docs:ping&kind=function&$WALL"
check_body "ancestor resolution"     "ok"   -X GET  --data-binary 'echo ok' "$B/act/docs/42:ping"
# Unbound verb at the service root (/:verb).
check_code "upload :bulkPing"        201    -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=:bulkPing&kind=action&$WALL"
check_body "unbound root verb"       "hey"  -X POST --data-binary 'echo hey' "$B/act/:bulkPing"
# `/a/:x` is the route `/a:x` (restactd#1482): the same verb, bound or {id}-bound, and a second `:verb` is 501.
check_body "alias /a/:x invokes a:x"          "ok"        -X GET  --data-binary 'echo ok' "$B/act/docs/:ping"
check_body "alias on an {id}-bound route"     "bound-ok"  -X GET  --data-binary 'echo bound-ok' "$B/act/docs/42/:wc"
check_code "alias /a/:x/meta = a:x/meta"      200         -X GET  "$B/act/docs/:ping/meta"
# The same alias where the object's items have a route of their own.
check_code "upload schedules:ping (fn)"       201         -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=schedules:ping&kind=function&$WALL"
check_body "alias at an item route"           "ok"        -X GET  --data-binary 'echo ok' "$B/act/schedules/:ping"
check_code "a plain id stays the item's"      404         -X GET  "$B/act/schedules/ping"
check_code "second :verb after a verb -> 501"       501 -X GET  "$B/act/docs:ping/:y"
check_code "second :verb via the alias -> 501"      501 -X GET  "$B/act/docs/:ping/:y"
check_code "second :verb after a property -> 501"   501 -X GET  "$B/act/docs:ping/meta/:y"
check_code "two verbs in one segment -> 501"        501 -X POST "$B/act/docs:ping:y"
check_code "second :verb on PUT -> 501"             501 -X PUT  -H "$JA" --data-binary '{}' "$B/act/docs:ping/:y"
check_body "second :verb names unsupported-feature" "unsupported-feature" -X GET "$B/act/docs/:ping/:y"

say "ADR-0108 D7: readers:<path> verb-policy matcher (live, fails closed)"
# This host is anonymous-open, so the principal is anonymous: a reader is admitted
# (200); once the object's read policy no longer admits it the SAME verb refuses
# (401 for an anonymous caller, 403 for an authenticated one), with no redeploy.
check_code "PUT readers object (public read)" 201 -X PUT -H "$JA" --data-binary '{"n":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/rdr/ws"
check_code "upload rdr:run" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=rdr:run&kind=action&exec=owner&$WALL"
check_code "PUT policy execute readers:rdr/ws" 204 -X PUT -H "$JA" --data-binary '{"execute":["readers:rdr/ws"]}' "$B/act/rdr:run/policy"
check_code "granted reader invokes readers: verb" 200 -X POST --data-binary 'echo hi' "$B/act/rdr:run"
check_code "PUT readers object (read revoked)" 204 -X PUT -H "$JA" --data-binary '{"n":"1","$policy":{"read":["sub:nobody"],"write":["owner"],"delete":["owner"]}}' "$B/act/rdr/ws"
check_code "non-reader refused on the next call (live)" 401 -X POST --data-binary 'echo hi' "$B/act/rdr:run"

say "Data plane: a non-empty write with no Content-Type is refused (restact#660)"
# '-H "Content-Type:"' removes the header curl would add for -d, so the body goes out unlabelled.
check_code "unlabelled JSON PUT -> 415" 415 -X PUT -H 'Content-Type:' --data-binary '{"k":"v"}' "$B/act/nolabel660/a"
check_body "unlabelled PUT is an invalid-input problem" "invalid-input" -X PUT -H 'Content-Type:' --data-binary '{"k":"v"}' "$B/act/nolabel660/a"
check_code "the refused PUT wrote nothing" 404 "$B/act/nolabel660/a"
check_code "the same body labelled application/json -> 201" 201 -X PUT -H "$JA" --data-binary '{"k":"v"}' "$B/act/nolabel660/a"
check_code "a labelled binary PUT -> 201" 201 -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'abc' "$B/act/nolabel660/bin"
check_code "a labelled binary PUT again (replace) -> 204" 204 -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'abcd' "$B/act/nolabel660/bin"

say "restactd#863: U+0000 is refused on every write surface (PostgreSQL cannot hold it)"
check_code "data-plane PUT with a U+0000 value -> 400" 400 -X PUT -H "$JA" --data-binary '{"k":"a\u0000b"}' "$B/act/nul863/a"
check_body "the refusal names the U+0000 rule" "U+0000" -X PUT -H "$JA" --data-binary '{"k":"a\u0000b"}' "$B/act/nul863/a"
check_code "the refused PUT wrote nothing" 404 "$B/act/nul863/a"
check_code "GET of a URL path holding %00 -> 400" 400 "$B/act/nul863/a%00b"
check_code "control: U+0001 and the text backslash-u0000 are accepted -> 201" 201 -X PUT -H "$JA" --data-binary '{"k":"a\u0001b","t":"\\u0000"}' "$B/act/nul863/ctl"

say "Verb-property management plane (code/policy/meta; anonymous owner)"
check_code "upload mgmt:op (function)"   201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=mgmt:op&kind=function&exec=public&$WALL"
check_code "GET :verb/code -> 200"       200 -X GET "$B/act/mgmt:op/code"
check_code "conditional GET (If-None-Match *) -> 304" 304 -X GET -H 'If-None-Match: *' "$B/act/mgmt:op/code"
check_body "GET :verb/meta kind=function" "function" -X GET "$B/act/mgmt:op/meta"
check_body "GET :verb/policy execute=public" "\"execute\":\"public\"" -X GET "$B/act/mgmt:op/policy"
check_header "OPTIONS :verb/code Allow PUT" "PUT" -X OPTIONS "$B/act/mgmt:op/code"
# ADR-0206: meta's route/verb are the discovery entry's, grants is a list, and every GET property serves HEAD.
if command -v python3 >/dev/null 2>&1; then
  _META="$(curl -gs "$B/act/mgmt:op/meta")"; _DISC="$(curl -gs "$B/.well-known/restact")"
  if _META="$_META" _DISC="$_DISC" python3 -c "
import os,json
m=json.loads(os.environ['_META']); d=json.loads(os.environ['_DISC'])
e=[x for x in d['verbs'] if x['route']=='mgmt:op'][0]
assert m['route']==e['route'] and m['verb']==e['verb'] and 'ownedByCaller' not in m
assert isinstance(m['grants'],list) and m['owner'] and 'maxDurationSeconds' in m['limits']
" 2>/dev/null; then ok "meta route and verb equal the discovery entry; grants, owner and limits are members"; else bad "meta must equal the discovery entry's route/verb and carry grants/owner/limits (got: $_META)"; fi
else ok "meta equals the discovery entry (skipped: no python3)"; fi
check_header "OPTIONS :verb/meta Allow names HEAD" "HEAD" -X OPTIONS "$B/act/mgmt:op/meta"
check_header "OPTIONS :verb/code Allow names HEAD" "HEAD" -X OPTIONS "$B/act/mgmt:op/code"
check_code "HEAD :verb/meta -> 200" 200 -I "$B/act/mgmt:op/meta"
_HLEN="$(curl -gsI "$B/act/mgmt:op/meta" | awk 'tolower($1)=="content-length:"{gsub(/\r/,"",$2); print $2}')"
_GLEN="$(curl -gs "$B/act/mgmt:op/meta" | wc -c | tr -d ' ')"
if [ -n "$_HLEN" ] && [ "$_HLEN" = "$_GLEN" ]; then ok "HEAD :verb/meta Content-Length equals the GET body ($_HLEN)"; else bad "HEAD :verb/meta Content-Length '$_HLEN' != GET body length '$_GLEN'"; fi
check_code "PUT code wrong type -> 415"  415 -X PUT -H 'Content-Type: text/plain' --data-binary 'x' "$B/act/mgmt:op/code"
check_code "PUT code (anon owner) -> 204" 204 -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/mgmt:op/code"
# Policy parsing fails CLOSED: a valid visibility token applies, but an
# unrecognized one (a typo like "Owner"/"private") is a 400 — never silently
# coerced to public, which would open the verb up.
check_code "PUT policy valid (execute owner) -> 204" 204 -X PUT -H 'Content-Type: application/json' --data-binary '{"execute":"owner"}' "$B/act/mgmt:op/policy"
check_code "PUT policy bad visibility -> 400 (fail-closed)" 400 -X PUT -H 'Content-Type: application/json' --data-binary '{"execute":"Owner"}' "$B/act/mgmt:op/policy"
check_code "DELETE code -> 204"          204 -X DELETE "$B/act/mgmt:op/code"
check_code "GET deleted verb code -> 404" 404 -X GET "$B/act/mgmt:op/code"

say "Saving code at a path: create the definition, edit it, or 404"
check_code "upload ovs/{id}:op"                              201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=ovs/{id}:op&kind=action&exec=public&$WALL"
check_code "PUT code at an inherited path -> 201"            201 -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/ovs/7:op/code"
check_code "PUT code there again: an edit -> 204"            204 -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/ovs/7:op/code"
check_code "PUT code where nothing is inherited -> 404"      404 -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/ovs/7:none/code"
check_body "... naming the way to create one" "POST /act/modules" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/ovs/7:none/code"

say "#862: the deployed route is at most 1024 bytes"
LONG_OBJ=$(printf 'x%.0s' $(seq 1 1022))
check_code "upload a 1024-byte route -> 201" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=${LONG_OBJ}:v&kind=action&$WALL"
check_code "upload a 1025-byte route -> 400" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=${LONG_OBJ}x:v&kind=action&$WALL"
check_code "DELETE :code on the 1024-byte verb -> 204 (a stored verb is removable; DELETE is not length-checked)" 204 -X DELETE "$B/act/${LONG_OBJ}:v/code"
CALLS257=$(for i in $(seq 1 257); do printf 'c%s:v,' "$i"; done)
check_code "upload with 257 calls entries -> 400" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bound:calls&kind=action&$WALL&calls=${CALLS257%,}"
PROD257="text/plain;x=$(printf 'a%.0s' $(seq 1 244))"
check_code "upload with a 257-byte produces -> 400" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bound:prod&kind=action&$WALL&produces=$PROD257"

say "Deploy and path strictness: a URL in calls, bytes that are not UTF-8"
check_code "upload with calls=https://... -> 400" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=strict:scheme&kind=action&calls=https://other.example/act/a:b&$WALL"
check_body "... and names invalid-input" "invalid-input" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=strict:scheme&kind=action&calls=https://other.example/act/a:b&$WALL"
check_nbody "... and the refused verb is not in discovery" "strict:scheme" "$B/.well-known/restact"
check_code "upload with verb=a%FF:x&kind=action -> 400" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=strictu8%FF:x&kind=action&$WALL"
check_nbody "... and nothing named strictu8 is in discovery" "strictu8" "$B/.well-known/restact"
check_code "GET /act/a%FF -> 400" 400 -X GET "$B/act/strictu8%FF"
check_body "... with an invalid-input problem body" '"restact_code":"invalid-input"' -X GET "$B/act/strictu8%FF"
check_code "PUT /act/a%FF -> 400" 400 -X PUT -H 'Content-Type: application/json' --data-binary '{"k":"v"}' "$B/act/strictu8%FF"
check_body "... with an invalid-input problem body (PUT)" '"restact_code":"invalid-input"' -X PUT -H 'Content-Type: application/json' --data-binary '{"k":"v"}' "$B/act/strictu8%FF"
check_code "GET /operations/a%FF -> 400" 400 -X GET "$B/operations/strictu8%FF"
check_body "... with an invalid-input problem body (operation id)" '"restact_code":"invalid-input"' -X GET "$B/operations/strictu8%FF"

say "ADR-0102: verb description (declared at deploy, carried in discovery)"
check_code "upload desc:hasText (with description)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=desc:hasText&kind=action&description=Counts%20the%20words.&$WALL"
check_body "description reaches discovery" '"description":"Counts the words."' "$B/.well-known/restact"
check_body "description reaches :meta"     '"description":"Counts the words."' -X GET "$B/act/desc:hasText/meta"
# A POST replacement WITHOUT the parameter re-declares every deploy-time
# profile field (exactly like `produces`) — the description clears.
check_code "redeploy desc:hasText (no description)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=desc:hasText&kind=action&$WALL"
check_json "description gone from discovery after redeploy" \
  "'description' not in next(v['verb'] for v in d['verbs'] if v['route'] == 'desc:hasText')" \
  "$B/.well-known/restact"
check_json "description gone from :meta after redeploy" \
  "'description' not in d['verb']" \
  "$B/act/desc:hasText/meta"

say "Clean examples: word-count (function) + summarize (action composes it)"
check_code "upload docs:wordCount (function)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=docs:wordCount&kind=function&$WALL"
check_body "wordCount counts 5"      "5"    -X GET --data-binary 'the quick brown fox jumps' "$B/act/docs:wordCount"
check_code "upload docs:summarize (action, composes)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$SUM" "$B/act/modules?verb=docs:summarize&kind=action&calls=docs:wordCount&$WALL"
check_body "summarize composes wordCount" "summary (5 words)" -X POST --data-binary 'the quick brown fox jumps' "$B/act/docs:summarize"

say "Wall-clock epoch timeout (high fuel, short wall -> epoch fires before fuel)"
check_code "upload slow:op"         201    -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=slow:op&kind=action&fuel=50000000000&wall_ms=500"
check_code "epoch deadline kills loop" 504 -X POST --data-binary 'loop'    "$B/act/slow:op"
# A verb that returns its own error: any body makes it wait past its wall first, so the error comes back late.
# The WAT is in host/src/tests/late_guest_error_tests.rs.
# The in-time case has its own route with a wall it cannot miss under load.
check_code "upload slow:errintime"  201    -X POST -H 'Content-Type: application/wasm' --data-binary @scripts/fixtures/late_error.wasm "$B/act/modules?verb=slow:errintime&kind=action&wall_ms=30000"
check_code "its error inside the wall keeps its code" 422 -X POST "$B/act/slow:errintime"
check_code "upload slow:err"        201    -X POST -H 'Content-Type: application/wasm' --data-binary @scripts/fixtures/late_error.wasm "$B/act/modules?verb=slow:err&kind=action&wall_ms=500"
check_code "its error past the wall -> 504"           504 -X POST --data-binary 'wait' "$B/act/slow:err"
check_body "its error past the wall is a timeout" '"restact_code":"timeout"' -X POST --data-binary 'wait' "$B/act/slow:err"

say "Composition"
check_body "1-level compose"        "via demo:other: hi"   -X POST --data-binary 'call demo:other echo hi' "$B/act/demo:run"
check_code "upload wrap:a"          201    -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=wrap:a&kind=action&calls=demo:run&$WALL"
check_body "2-level compose"        "via demo:run: via demo:other: deep" -X POST --data-binary 'call demo:run call demo:other echo deep' "$B/act/wrap:a"
# Composition errors must surface with the FROZEN restact_code + HTTP status
# (draft §Errors), even though they originate in a sub-invocation that
# round-trips through the guest: not-declared->403, cycle->508, sub-cpu->429.
check_body "undeclared call denied" "not-declared"         -X POST --data-binary 'call demo:run x' "$B/act/demo:other"
check_code "undeclared -> 403"      403    -X POST --data-binary 'call demo:run x' "$B/act/demo:other"
check_code "upload loopy:a"         201    -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=loopy:a&kind=action&calls=loopy:a&$WALL"
check_body "cycle code"             "composition-cycle"    -X POST --data-binary 'call loopy:a echo hi' "$B/act/loopy:a"
check_code "cycle -> 508"           508    -X POST --data-binary 'call loopy:a echo hi' "$B/act/loopy:a"
check_body "sub-verb CPU limit"     "cpu-budget"           -X POST --data-binary 'call demo:other loop' "$B/act/demo:run"
check_code "sub-verb cpu -> 429"    429    -X POST --data-binary 'call demo:other loop' "$B/act/demo:run"
# E-3 attenuation: a verb whose code imports compose but is GRANTED no compose
# (compose=deny) cannot compose, even though the call edge is declared.
check_code "upload noco:run (compose denied)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=noco:run&kind=action&calls=demo:other&compose=deny&$WALL"
check_body "attenuated: compose not granted" "forbidden" -X POST --data-binary 'call demo:other echo hi' "$B/act/noco:run"
check_code "attenuated -> 403"      403    -X POST --data-binary 'call demo:other echo hi' "$B/act/noco:run"

# M3: idempotency replay needs a STABLE identity. This smoke host is anonymous-only,
# and every anonymous caller shares one label, so honoring an anonymous key would let
# one caller replay/skip another's action — so an ANONYMOUS key is IGNORED (the
# request always re-executes). Authenticated replay is covered by the host unit tests
# (the `idempotency_key_replays_per_route` case of `composition_errors_surface_frozen_cases`) and the conformance suite (REC/IDEM-01).
say "Idempotency-Key (M3: ignored for an anonymous caller — re-executes)"
check_body "first key -> alpha"          "alpha" -X POST -H 'Idempotency-Key: K1' --data-binary 'echo alpha' "$B/act/demo:run"
check_body "anon key re-executes -> beta" "beta" -X POST -H 'Idempotency-Key: K1' --data-binary 'echo beta' "$B/act/demo:run"

say "Asynchronous operations (F-4: Prefer: respond-async; AIP-151)"
check_code "async invoke -> 202"     202    -X POST -H 'Prefer: respond-async' --data-binary 'echo x' "$B/act/demo:run"
ASYNC_RESP="$(curl -gs -D - -X POST -H 'Prefer: respond-async' --data-binary 'echo polled' "$B/act/demo:run" | tr -d '\r')"
LOC="$(printf '%s\n' "$ASYNC_RESP" | awk -F': ' 'tolower($1)=="location"{print $2}')"
[ -n "$LOC" ] && ok "202 carries Location: $LOC" || bad "no Location header"
# The 202 body is the operation resource in its first state.
ASYNC_BODY="$(printf '%s\n' "$ASYNC_RESP" | awk 'f{print} /^$/{f=1}')"
ASYNC_SHAPE="$(printf '%s' "$ASYNC_BODY" | python3 -c "import sys,json
d=json.load(sys.stdin)
print('ok' if d=={'name':'operations/'+sys.argv[1].rpartition('/')[2],'done':False} else 'bad:'+json.dumps(d))" "$LOC" 2>&1)"
[ "$ASYNC_SHAPE" = ok ] && ok "202 body is the operation resource {name,done:false}" || bad "202 body shape: $ASYNC_SHAPE"
done_body=""
for _ in $(seq 1 50); do
  done_body="$(curl -gs "$B$LOC")"
  case "$done_body" in *'"done":true'*) break ;; esac
  sleep 0.1
done
case "$done_body" in *'polled'*) ok "operation completed with result (got: $done_body)" ;; *) bad "operation did not complete: $done_body" ;; esac
check_code "GET unknown operation -> 404" 404 "$B/operations/op-nope"
CLOC="$(curl -gs -o /dev/null -D - -X POST -H 'Prefer: respond-async' --data-binary 'loop' "$B/act/demo:run" | tr -d '\r' | awk -F': ' 'tolower($1)=="location"{print $2}')"
cancel_body="$(curl -gs -X DELETE "$B$CLOC")"
case "$cancel_body" in *cancel*) ok "DELETE operation -> cancellation (got: $cancel_body)" ;; *) bad "cancel failed: $cancel_body" ;; esac

say "Declared data properties (ADR-0020: shared / instance / final)"
RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PYRUNNER=examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
if [ -f "$RUNNER" ] && [ -f examples/playground/examples/counter.js ]; then
  CJS="$(cat examples/playground/examples/counter.js)"
  JS='Content-Type: text/javascript'; JA='Content-Type: application/json'
  Q='&kind=action&lang=text/javascript'
  # shared: one `count` across all {id} instances.
  check_code "deploy dp/{id}:bump (js)" 201 -X POST -H "$JS" --data-binary "$CJS" "$B/act/modules?verb=dp/{id}:bump$Q&$WALL"
  check_code "declare count shared -> 204"  204 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"count","scope":"shared"}]}' "$B/act/dp/{id}:bump/props"
  check_body "shared dp/1 -> count 1"       '"count":1' -X POST "$B/act/dp/1:bump"
  check_body "shared dp/2 -> count 2 (shared across ids)" '"count":2' -X POST "$B/act/dp/2:bump"
  # instance (undeclared): independent per id (regression).
  check_code "deploy dpi/{id}:bump (js)" 201 -X POST -H "$JS" --data-binary "$CJS" "$B/act/modules?verb=dpi/{id}:bump$Q&$WALL"
  check_body "instance dpi/1 -> count 1"    '"count":1' -X POST "$B/act/dpi/1:bump"
  check_body "instance dpi/2 -> count 1 (independent)" '"count":1' -X POST "$B/act/dpi/2:bump"
  # final: a second write to a write-once property -> 409 property-final.
  check_code "deploy dpf/{id}:bump (js)" 201 -X POST -H "$JS" --data-binary "$CJS" "$B/act/modules?verb=dpf/{id}:bump$Q&$WALL"
  check_code "declare count final -> 204"   204 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"count","final":true}]}' "$B/act/dpf/{id}:bump/props"
  check_code "final 1st bump -> 200"        200 -X POST "$B/act/dpf/3:bump"
  check_code "final 2nd bump -> 409"        409 -X POST "$B/act/dpf/3:bump"
  check_body "final 2nd is property-final"  'property-final' -X POST "$B/act/dpf/3:bump"
else
  skip_or_fail "data-properties — JS runner unavailable (run scripts/build-js-runner.sh)"
fi

say "JavaScript scripting tier (ADR-0024)"
if [ -f "$RUNNER" ]; then
  JS='Content-Type: text/javascript'
  check_body "discovery advertises source-languages"       "source-languages" "$B/.well-known/restact"
  check_body "accepted languages include text/javascript"  "text/javascript"  "$B/.well-known/restact"
  check_body "bootstrapped js hello greets"                "Hello, Ada!"      "$B/act/hello:greet?input=Ada"
  check_code "deploy js function -> 201" 201 -X POST -H "$JS" --data-binary 'function invoke(i){return "js:"+i;}' "$B/act/modules?verb=jst:echo&kind=function&lang=text/javascript&$WALL"
  check_body "invoke js function"        "js:hey"  "$B/act/jst:echo?input=hey"
  # Declared query parameters (restactd#2206): the core refuses what a verb does not declare, on any host.
  check_code "query: an undeclared name on a JS function -> 400" 400 "$B/act/jst:echo?input=hey&zz=1"
  check_body "query: ... naming the parameter" "zz" "$B/act/jst:echo?zz=1"
  check_body "query: ... as the problem's source" '"parameter"' "$B/act/jst:echo?zz=1"
  check_code "query: a _ name -> 400" 400 "$B/act/jst:echo?_x=1"
  check_code "query: an escaped _ name -> 400" 400 "$B/act/jst:echo?%5Fx=1"
  check_code "query: access_token -> 400" 400 "$B/act/jst:echo?access_token=abc"
  check_nbody "query: access_token is never echoed" "abc" "$B/act/jst:echo?access_token=abc"
  check_code "query: input on an action -> 400" 400 -X POST --data-binary 'echo ok' "$B/act/demo:run?input=x"
  check_code "query: an undeclared name on a wasm action -> 400" 400 -X POST --data-binary 'echo ok' "$B/act/demo:run?zz=1"
  check_body "query: control: the same action without a parameter runs" "ok" -X POST --data-binary 'echo ok' "$B/act/demo:run"
  check_code "query: an unrouted path with access_token is still 400 (before resolution)" 400 "$B/act/no:such?access_token=x"
  check_code "query: an unrouted path with a verb-dependent name stays 404" 404 "$B/act/no:such?zz=1"
  # Hook names on the JS source path (#1092): an `on[A-Z]...` name is a hook name, an action only.
  check_code "js onFoo as a function -> 400" 400 -X POST -H "$JS" --data-binary 'function invoke(i){return "x";}' "$B/act/modules?verb=jhk1092:onFoo&kind=function&lang=text/javascript&$WALL"
  check_code "js onFoo as an action -> 201"  201 -X POST -H "$JS" --data-binary 'function invoke(i){return "x";}' "$B/act/modules?verb=jhk1092:onFoo&kind=action&lang=text/javascript&$WALL"
  check_code "js online as a function -> 201" 201 -X POST -H "$JS" --data-binary 'function invoke(i){return "x";}' "$B/act/modules?verb=jhk1092:online&kind=function&lang=text/javascript&$WALL"
  # Restact-Read-Set only where `targeted-invalidation` is advertised (#1092). The ui+json view reads a
  # seeded object, so the header is real here; the same assertion holds on a host that withdraws the token.
  check_code "seed rs1092/data"        201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/rs1092/data"
  check_code "deploy rs1092:view (ui+json, reads rs1092/data)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ obj.getAt("rs1092/data","k"); return "{}"; }' "$B/act/modules?verb=rs1092:view&kind=function&produces=application%2Fvnd.restact.ui%2Bjson&lang=text/javascript&$WALL"
  RS_HDRS="$(curl -gs -o /dev/null -D - "$B/act/rs1092:view" | tr -d '\r' | tr 'A-Z' 'a-z')"
  case "$RS_HDRS" in *"content-type: application/vnd.restact.ui+json"*) ok "rs1092:view answers ui+json (the probe ran)" ;; *) bad "rs1092:view did not answer ui+json: $RS_HDRS" ;; esac
  if curl -gs "$B/.well-known/restact" | grep -q '"targeted-invalidation"'; then RS_ADV=1; else RS_ADV=0; fi
  case "$RS_HDRS" in *"restact-read-set"*) RS_HAS=1 ;; *) RS_HAS=0 ;; esac
  if [ "$RS_ADV" = "$RS_HAS" ]; then ok "Restact-Read-Set emitted iff targeted-invalidation is advertised (advertised=$RS_ADV)"; else bad "Restact-Read-Set emitted=$RS_HAS but targeted-invalidation advertised=$RS_ADV (#1092)"; fi
  [ "$RS_ADV" = 1 ] && case "$RS_HDRS" in *"restact-read-set: rs1092/data"*) ok "the exact read-set names the object read" ;; *) bad "advertised, but no exact Restact-Read-Set for rs1092/data: $RS_HDRS" ;; esac
  # Typed property values (ADR-0136, #816). Also the D8 redeploy cell: a JS verb deployed on THIS host
  # runs on the current runner. obj.set(k, 5) stores a typed number (it threw before), obj.get returns the number.
  check_code "deploy js typed round trip (ADR-0136)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ obj.set("n", 5); var v = obj.get("n"); return JSON.stringify([typeof v, v]); }' "$B/act/modules?verb=jtv/{id}:rt&kind=action&lang=text/javascript&$WALL"
  check_body "js obj.set(5)/get round trips a number" '["number",5]' -X POST --data x "$B/act/jtv/1:rt"
  check_body "js typed number is stored typed (data plane shows 5, not \"5\")" '"n":5' "$B/act/jtv/1"
  # Web globals (restactd#2198): TextDecoder over a binary object's bytes, plus the other new names, in one verb.
  check_code "PUT utf-8 bytes as a binary object (web globals)" 201 -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'héllo' "$B/act/jwg/1"
  check_code "deploy js web-globals digest" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ var d = new TextDecoder().decode(obj.getBytes().data); return JSON.stringify([d, structuredClone({ a: [1] }).a[0], new URL("http://a/b?x=1").searchParams.get("x"), navigator.userAgent, self === globalThis]); }' "$B/act/modules?verb=jwg/{id}:digest&kind=action&lang=text/javascript&$WALL"
  check_body "web globals: TextDecoder over obj.getBytes(), structuredClone, URL, navigator, self" '["héllo",1,"1","restactd",true]' -X POST --data x "$B/act/jwg/1:digest"
  check_header "GET :code default is JS source"     "text/javascript"  "$B/act/jst:echo/code"
  check_header "GET :code Accept wasm is component" "application/wasm" -H 'Accept: application/wasm' "$B/act/jst:echo/code"
  check_code "deploy throwing js -> 201" 201 -X POST -H "$JS" --data-binary 'function invoke(){throw new Error("boom");}' "$B/act/modules?verb=jst:boom&kind=function&lang=text/javascript&$WALL"
  check_body "invoke throwing js -> script-error" "script-error" "$B/act/jst:boom?input=x"
  check_code "unsupported language -> 415" 415 -X POST -H 'Content-Type: text/x-bogus' --data-binary 'x' "$B/act/modules?verb=bog:us&kind=function&lang=text/x-bogus&$WALL"
  # Compile-only syntax check at upload (ADR-0024): a parse error is rejected at
  # deploy; a valid-but-buggy script deploys and fails only at invoke.
  check_code "syntax error rejected at upload -> 422" 422 -X POST -H "$JS" --data-binary 'function invoke(x){ return ' "$B/act/modules?verb=jst:broken&kind=function&lang=text/javascript&$WALL"
  check_body "syntax error reports invalid-source" "invalid-source" -X POST -H "$JS" --data-binary 'function invoke(x){ return ' "$B/act/modules?verb=jst:broken2&kind=function&lang=text/javascript&$WALL"
  check_code "runtime-only error still deploys -> 201" 201 -X POST -H "$JS" --data-binary 'function invoke(x){ return nope.y; }' "$B/act/modules?verb=jst:rt&kind=function&lang=text/javascript&$WALL"
  check_body "runtime error surfaces at invoke" "script-error" "$B/act/jst:rt?input=x"
  # H1 regression: a host error the script CATCHES and replaces must surface as the
  # script's own throw (script-error), not leak the swallowed capability code.
  check_code "deploy swallow-then-throw -> 201" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ try { compose("nope:nope", i); } catch(e) {} throw new Error("after-catch"); }' "$B/act/modules?verb=jst:swallow&kind=action&lang=text/javascript&$WALL"
  check_body "swallowed host error not leaked -> script-error" "script-error" -X POST "$B/act/jst:swallow" --data 'x'
else
  skip_or_fail "JavaScript tier — JS runner unavailable (run scripts/build-js-runner.sh)"
fi

say "JavaScript capability gating + resource bounds (ADR-0024)"
if [ -f "$RUNNER" ]; then
  JS='Content-Type: text/javascript'; M="$B/act/modules"
  # restactd#932: smoke runs with no egress configured, so a plain script action
  # (no llm= flag, so llm is withheld) can never reach a model and its descriptor must
  # not claim it: no rest-act:plugin/llm, networkAccess "none" (discovery and :meta).
  check_code "deploy plain js action jllm:plain (no llm flag: withheld)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ return 1; }' "$M?verb=jllm:plain&kind=action&lang=text/javascript&$WALL"
  check_json "no-egress host: plain js action lists no llm (discovery)" \
    "'rest-act:plugin/llm' not in next(v['verb'] for v in d['verbs'] if v['route'] == 'jllm:plain')['capabilities']['interfaces']" \
    "$B/.well-known/restact"
  check_json "no-egress host: plain js action reports networkAccess none (discovery)" \
    "next(v['verb'] for v in d['verbs'] if v['route'] == 'jllm:plain')['capabilities']['networkAccess'] == 'none'" \
    "$B/.well-known/restact"
  check_json "no-egress host: plain js action lists no llm and no outbound (:meta)" \
    "'rest-act:plugin/llm' not in d['verb']['capabilities']['interfaces'] and d['verb']['capabilities']['networkAccess'] == 'none'" \
    "$B/act/jllm:plain/meta"
  # The deploy's own 201 body reports effective imports, not the runner's whole list.
  DEP201=$(curl -gs -X POST -H "$JS" --data-binary 'function invoke(i){ return 1; }' "$M?verb=jllm:plain2&kind=action&lang=text/javascript&$WALL")
  if printf '%s' "$DEP201" | python3 -c "import sys,json; d=json.load(sys.stdin); I=d['imports']; sys.exit(0 if (any(i.startswith('rest-act:plugin/host') for i in I) and not any(i.startswith('rest-act:plugin/llm') for i in I)) else 1)" 2>/dev/null; then
    ok "no-egress host: the deploy 201 body lists no llm import, keeps host (restactd#932)"
  else
    bad "no-egress host: the deploy 201 body lists an llm import or lacks host: $DEP201"
  fi
  # Vacuity guard: the descriptor was found (a rename of the route breaks this loudly).
  check_json "jllm:plain is present in discovery" \
    "any(v['route'] == 'jllm:plain' for v in d['verbs'])" \
    "$B/.well-known/restact"
  # A JS verb gets the runner's full surface (log/compose/object), but each
  # capability is contained by the SAME per-verb gates as a hand-written wasm verb
  # — there is no JS-specific deny-default. These assert the gates actually bite.
  #
  # compose is gated by allowed_calls: an UNDECLARED target is denied (not-declared
  # -> 403) — and the SAME script with the target declared composes fine, proving
  # it is gated, not blanket-blocked.
  check_code "deploy jc:nocall (composes; calls= omitted)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ return compose("jst:echo", i); }' "$M?verb=jc:nocall&kind=action&lang=text/javascript&$WALL"
  check_code "js undeclared compose -> 403"          403 -X POST --data 'x' "$B/act/jc:nocall"
  check_body "js undeclared compose -> not-declared" "not-declared" -X POST --data 'x' "$B/act/jc:nocall"
  check_code "deploy jc:cancall (calls=jst:echo)"    201 -X POST -H "$JS" --data-binary 'function invoke(i){ return compose("jst:echo", i); }' "$M?verb=jc:cancall&kind=action&calls=jst:echo&lang=text/javascript&$WALL"
  check_body "js declared compose runs callee (gated, not blocked)" "js:hey" -X POST --data 'hey' "$B/act/jc:cancall"
  # object data is gated by the grant: object=deny withholds it -> forbidden (403).
  check_code "deploy jo:noobj (object=deny)"         201 -X POST -H "$JS" --data-binary 'function invoke(i){ obj.set("k","v"); return "ok"; }' "$M?verb=jo:noobj&kind=action&object=deny&lang=text/javascript&$WALL"
  check_code "js object write denied -> 403"         403 -X POST --data 'x' "$B/act/jo:noobj"
  check_body "js object write denied -> forbidden"   "forbidden" -X POST --data 'x' "$B/act/jo:noobj"

  # ADR-0033: object introspection (obj.shape) + cross-object write (obj.setAt).
  JA='Content-Type: application/json'
  check_code "deploy cat:probe (js obj.shape)"       201 -X POST -H "$JS" --data-binary 'function invoke(i){ return JSON.stringify(obj.shape()); }' "$M?verb=cat:probe&kind=action&lang=text/javascript&$WALL"
  check_code "seed object cat"                       201 -X PUT -H "$JA" -d '{"title":"x"}' "$B/act/cat"
  check_code "seed child cat/sub"                    201 -X PUT -H "$JA" -d '{"y":"1"}' "$B/act/cat/sub"
  check_body "js shape lists a property"             "title"   -X POST --data 'x' "$B/act/cat:probe"
  check_body "js shape lists a child object"         "cat/sub" -X POST --data 'x' "$B/act/cat:probe"
  check_body "js shape lists a verb name"            "probe"   -X POST --data 'x' "$B/act/cat:probe"
  check_code "deploy jsa:writer (js obj.setAt)"      201 -X POST -H "$JS" --data-binary 'function invoke(i){ obj.setAt("tgt","note", i); return "ok"; }' "$M?verb=jsa:writer&kind=action&lang=text/javascript&$WALL"
  check_code "js setAt writes a foreign object -> 200" 200 -X POST --data 'hello' "$B/act/jsa:writer"
  check_body "the foreign object got the value"      "hello" "$B/act/tgt"

  # Resource bounds: the host fuel/epoch/stack limits bound a hostile script the
  # same as any wasm verb (the compile-only upload check does NOT run the script).
  # A tight infinite loop trips the fuel cap (429) or the wall-clock deadline (504).
  check_code "deploy jb:loop (while(true))"          201 -X POST -H "$JS" --data-binary 'function invoke(i){ while(true){} }' "$M?verb=jb:loop&kind=function&lang=text/javascript"
  check_code_any "js infinite loop bounded -> 504|429" "504|429" --max-time 10 "$B/act/jb:loop?input=x"
  # Unbounded recursion is the verb's memory limit: the runner keeps its own stack limit, and the overflow
  # is uncatchable, so a guest try/catch around it catches nothing and answers the same 507. The
  # follow-up liveness check asserts the host survives.
  check_code "deploy jr:rec (unbounded recursion)"   201 -X POST -H "$JS" --data-binary 'function invoke(i){ function r(n){ return r(n+1) + 1; } return r(0); }' "$M?verb=jr:rec&kind=function&lang=text/javascript&$WALL"
  check_code_any "js deep recursion bounded -> 507" "507" --max-time 10 "$B/act/jr:rec?input=x"
  check_code "deploy jr:reccatch (recursion inside try/catch)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ function r(n){ return r(n+1) + 1; } try { return r(0); } catch (e) { return "caught"; } }' "$M?verb=jr:reccatch&kind=function&lang=text/javascript&$WALL"
  check_code_any "js recursion in try/catch is not caught -> 507" "507" --max-time 10 "$B/act/jr:reccatch?input=x"
  check_body "js recursion in try/catch is memory-limit" "memory-limit" --max-time 10 "$B/act/jr:reccatch?input=x"
  check_body "host survives deep-recursion overflow" "Hello, Ada!" "$B/act/hello:greet?input=Ada"
  # A deeply nested JSON text is the same overflow in the parser (the parser's nesting is bounded by the runner's stack,
  # not by a count): 507 memory-limit, and the next call on the same verb is served.
  check_code "deploy jr:deepparse (30,000 levels of arrays)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ return String(JSON.parse("[".repeat(30000) + "]".repeat(30000)).length); }' "$M?verb=jr:deepparse&kind=function&lang=text/javascript&$WALL"
  check_code "deploy jr:deepobj (30,000 levels of objects)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ return typeof JSON.parse("{\"a\":".repeat(30000) + "1" + "}".repeat(30000)); }' "$M?verb=jr:deepobj&kind=function&lang=text/javascript&$WALL"
  for v in jr:deepparse jr:deepobj; do
    check_code_any "js deep JSON.parse at $v -> 507" "507" --max-time 10 "$B/act/$v?input=x"
    check_body "js deep JSON.parse at $v is memory-limit" "memory-limit" --max-time 10 "$B/act/$v?input=x"
  done
  check_code "deploy jr:shallowparse (the same verb at 3 levels)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ return String(JSON.parse("[[[1]]]").length); }' "$M?verb=jr:shallowparse&kind=function&lang=text/javascript&$WALL"
  check_body "a JSON.parse is served after a deep one" "1" --max-time 10 "$B/act/jr:shallowparse?input=x"
  check_body "host survives deep JSON.parse overflow" "Hello, Ada!" "$B/act/hello:greet?input=Ada"
  # A JS heap bomb is contained and the host survives it: exhausting the engine's own 24 MiB heap is the
  # verb's memory limit, 507 `memory-limit` (ADR-0171), at the default memory, mem_mb=128 and mem_mb=16.
  # The catching bomb below pins the engine's own cap: the host's wasm limiter alone would let it reach
  # about 30 chunks at the default memory and all 64 at mem_mb=128.
  BOMBJS='function invoke(i){ var a=[]; for(var n=0;n<64;n++){ a.push(new Uint8Array(1048576).fill(1)); } return "UNBOUNDED-"+a.length; }'
  check_code "deploy jm:heap (unbounded allocation)" 201 -X POST -H "$JS" --data-binary "$BOMBJS" "$M?verb=jm:heap&kind=function&lang=text/javascript&$WALL"
  check_code "deploy jm:heap128 (unbounded allocation, mem_mb=128)" 201 -X POST -H "$JS" --data-binary "$BOMBJS" "$M?verb=jm:heap128&kind=function&lang=text/javascript&$WALL&mem_mb=128"
  check_code "deploy jm:heap16 (unbounded allocation, mem_mb=16)" 201 -X POST -H "$JS" --data-binary "$BOMBJS" "$M?verb=jm:heap16&kind=function&lang=text/javascript&$WALL&mem_mb=16"
  for v in jm:heap jm:heap128 jm:heap16; do
    check_code "js heap bomb is the memory limit at $v -> 507" 507 --max-time 30 "$B/act/$v?input=x"
    check_body "js heap bomb at $v is memory-limit"    "memory-limit" --max-time 30 "$B/act/$v?input=x"
  done
  # The text says which bound refused: the runner's cap at the default and 128 MiB, the store limit at 16 MiB.
  for v in jm:heap jm:heap128; do
    check_body "js heap bomb at $v names the script heap limit" "script heap limit exceeded" --max-time 30 "$B/act/$v?input=x"
  done
  check_body "js heap bomb at jm:heap16 names the memory limit" "memory limit exceeded" --max-time 30 "$B/act/jm:heap16?input=x"
  # A script that only writes the engine's out-of-memory text raised nothing: still its own script-error.
  check_code "deploy jm:forged (throws the OOM text)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ throw new Error("out of memory"); }' "$M?verb=jm:forged&kind=function&lang=text/javascript&$WALL"
  check_code "js forged OOM text stays script-error -> 422" 422 --max-time 30 "$B/act/jm:forged?input=x"
  check_body "js forged OOM text is script-error"    "script-error" --max-time 30 "$B/act/jm:forged?input=x"
  check_body "host survives the js heap bomb"        "Hello, Ada!" "$B/act/hello:greet?input=Ada"
  # A catching bomb is the memory limit too (ADR-0179); whether its catch ran is the runner's probe cells' to show. 16 chunks fit.
  FITJS='function invoke(i){ var a=[]; for(var n=0;n<16;n++){ a.push(new Uint8Array(1048576).fill(1)); } return "FIT-"+a.length+"-"; }'
  check_code "deploy jm:fit (16 chunks)"             201 -X POST -H "$JS" --data-binary "$FITJS" "$M?verb=jm:fit&kind=function&lang=text/javascript&$WALL"
  check_code "deploy jm:fit128 (16 chunks, mem_mb=128)" 201 -X POST -H "$JS" --data-binary "$FITJS" "$M?verb=jm:fit128&kind=function&lang=text/javascript&$WALL&mem_mb=128"
  for v in jm:fit jm:fit128; do
    check_body "js engine heap cap leaves room for 16 MiB at $v" "FIT-16-" --max-time 30 "$B/act/$v?input=x"
  done
  HEAPCAP='function invoke(i){ var a=[]; try { for(var n=0;n<64;n++){ a.push(new Uint8Array(1048576).fill(1)); } } catch(e){} return "HEAPCAP-"+a.length+"-"; }'
  check_code "deploy jm:cap (catching bomb)"         201 -X POST -H "$JS" --data-binary "$HEAPCAP" "$M?verb=jm:cap&kind=function&lang=text/javascript&$WALL"
  check_code "deploy jm:cap128 (catching bomb, mem_mb=128)" 201 -X POST -H "$JS" --data-binary "$HEAPCAP" "$M?verb=jm:cap128&kind=function&lang=text/javascript&$WALL&mem_mb=128"
  for v in jm:cap jm:cap128; do
    check_code "js catching heap bomb is not caught at $v -> 507" 507 --max-time 30 "$B/act/$v?input=x"
    check_body "js catching heap bomb at $v names the script heap limit" "script heap limit exceeded" --max-time 30 "$B/act/$v?input=x"
  done
  # A builtin that absorbs the refusal (a Promise executor turns its exception into a rejection) does not let the script
  # return a value: the runner answers from its own record of the refusal, and the script is stopped (ADR-0179).
  ABSORBJS='function invoke(i){ new Promise(function(){ new ArrayBuffer(1073741824); }); return "SURVIVED"; }'
  check_code "deploy jm:absorb (a Promise executor absorbs the refusal)" 201 -X POST -H "$JS" --data-binary "$ABSORBJS" "$M?verb=jm:absorb&kind=function&lang=text/javascript&$WALL"
  check_code "js refusal absorbed by a Promise executor -> 507" 507 --max-time 30 "$B/act/jm:absorb?input=x"
  check_body "js absorbed refusal is memory-limit" "script heap limit exceeded" --max-time 30 "$B/act/jm:absorb?input=x"
  check_nbody "js absorbed refusal never returns the script's value" "SURVIVED" --max-time 30 "$B/act/jm:absorb?input=x"
  # A forged host tag typed after an absorbed refusal never runs: the script is stopped first, so the answer is the host's
  # own fixed 507 and nothing the script wrote.
  FORGEDABSORB='function invoke(i){ new Promise(function(){ new ArrayBuffer(1073741824); }); throw new Error("\x01restact-host-error\x01memory-limit\x01FORGED-DETAIL"); }'
  check_code "deploy jm:forgedabsorb" 201 -X POST -H "$JS" --data-binary "$FORGEDABSORB" "$M?verb=jm:forgedabsorb&kind=function&lang=text/javascript&$WALL"
  check_code "js forged tag after an absorbed refusal -> 507" 507 --max-time 30 "$B/act/jm:forgedabsorb?input=x"
  check_nbody "js forged tag after an absorbed refusal does not ride on the answer" "FORGED-DETAIL" --max-time 30 "$B/act/jm:forgedabsorb?input=x"
  # A script-built InternalError is uncatchable: it skips the script's own catch and finally and ends script-error. It
  # grants nothing: a runner code forged in its message is invalid-input, never a host 507 or 429 (ADR-0147).
  check_code "deploy jie:skip (InternalError in try/catch/finally)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ try { throw new InternalError("boom"); } catch (e) { return "CAUGHT"; } finally { return "FINALLY-RAN"; } }' "$M?verb=jie:skip&kind=action&lang=text/javascript&$WALL"
  check_code "js InternalError skips catch and finally -> 422" 422 -X POST --data x --max-time 30 "$B/act/jie:skip"
  check_nbody "js InternalError never reaches its catch clause" "CAUGHT" -X POST --data x --max-time 30 "$B/act/jie:skip"
  check_nbody "js InternalError never reaches its finally clause" "FINALLY-RAN" -X POST --data x --max-time 30 "$B/act/jie:skip"
  check_code "deploy jie:forged (forged memory-limit tag in an InternalError)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ throw new InternalError("\x01restact-host-error\x01memory-limit\x01x"); }' "$M?verb=jie:forged&kind=function&lang=text/javascript&$WALL"
  check_body "js InternalError with a forged host tag stays invalid-input" "invalid-input" --max-time 30 "$B/act/jie:forged?input=x"
  # A callee that throws one hands its caller an ordinary catchable error: the caller's own catch runs.
  check_code "deploy jie:callee (throws an InternalError)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ throw new InternalError("callee"); }' "$M?verb=jie:callee&kind=action&lang=text/javascript&$WALL"
  check_code "deploy jie:caller (catches what compose raises)" 201 -X POST -H "$JS" --data-binary 'function invoke(i){ try { compose("jie:callee", i); return "NO-THROW"; } catch (e) { return "CALLER-CAUGHT"; } }' "$M?verb=jie:caller&kind=action&calls=jie:callee&lang=text/javascript&$WALL"
  check_body "a composed callee's InternalError reaches its caller as a catchable error" "CALLER-CAUGHT" -X POST --data x --max-time 30 "$B/act/jie:caller"
  check_body "...while the callee alone ends script-error (it does throw)" "script-error" -X POST --data x --max-time 30 "$B/act/jie:callee"
  # Oversized source is rejected at UPLOAD (MAX_SOURCE_BYTES) -> 422 invalid-source.
  BIGJS="$RUN_DIR/big-$RESTACT_TEST_PORT.js"
  python3 -c "print('function invoke(i){return i;}//' + 'x'*270000)" > "$BIGJS"
  check_code "js oversized source -> 422"            422 -X POST -H "$JS" --data-binary @"$BIGJS" "$M?verb=jb:big&kind=function&lang=text/javascript"
  check_body "js oversized source -> invalid-source" "invalid-source" -X POST -H "$JS" --data-binary @"$BIGJS" "$M?verb=jb:big2&kind=function&lang=text/javascript"
else
  skip_or_fail "JS capability/bounds — JS runner unavailable"
fi

say "Python scripting tier (ADR-0025)"
if [ -f "$PYRUNNER" ]; then
  PY='Content-Type: text/x-python'
  check_body "accepted languages include text/x-python"   "text/x-python"  "$B/.well-known/restact"
  check_body "bootstrapped py hello greets"               "Hello, Ada!"    "$B/act/hello-py:greet?input=Ada"
  check_code "deploy py function -> 201" 201 -X POST -H "$PY" --data-binary 'def invoke(i): return "py:"+i' "$B/act/modules?verb=pyt:echo&kind=function&lang=text/x-python&produces=text/plain&$WALL"
  check_body "invoke py function"        "py:hey"  "$B/act/pyt:echo?input=hey"
  check_header "py string verb answers its declared text/plain (#2201)" "text/plain" "$B/act/pyt:echo?input=hey"
  check_code "deploy py function with no produces -> 201" 201 -X POST -H "$PY" --data-binary 'def invoke(i): return {"v": i}' "$B/act/modules?verb=pyt:obj&kind=function&lang=text/x-python&$WALL"
  check_header "a script verb with no produces answers application/json (#2201)" "application/json" "$B/act/pyt:obj?input=hey"
  # Typed property values (ADR-0136, #816): an int crosses as json, so obj.get returns an int; before, obj.set(k, 5) stored "".
  check_code "deploy py typed round trip (ADR-0136)" 201 -X POST -H "$PY" --data-binary 'def invoke(i):
    obj.set("n", 5)
    return {"n": obj.get("n"), "int": isinstance(obj.get("n"), int)}' "$B/act/modules?verb=ptv/{id}:rt&kind=action&lang=text/x-python&$WALL"
  check_body "py obj.set(5)/get round trips an int" '{"n":5,"int":true}' -X POST --data x "$B/act/ptv/1:rt"
  check_body "py typed number is stored typed (data plane shows 5, not \"5\")" '"n":5' "$B/act/ptv/1"
  check_header "GET :code default is Python source"  "text/x-python"    "$B/act/pyt:echo/code"
  check_header "GET :code Accept wasm is component"  "application/wasm" -H 'Accept: application/wasm' "$B/act/pyt:echo/code"
  check_code "deploy raising py -> 201" 201 -X POST -H "$PY" --data-binary 'def invoke(i): raise Exception("boom")' "$B/act/modules?verb=pyt:boom&kind=function&lang=text/x-python&$WALL"
  check_body "invoke raising py -> script-error" "script-error" "$B/act/pyt:boom?input=x"
  # Parse-only syntax check at upload (ADR-0025): a parse error is rejected at
  # deploy; a valid-but-buggy script deploys and fails only at invoke.
  check_code "py syntax error rejected at upload -> 422" 422 -X POST -H "$PY" --data-binary 'def invoke(i:' "$B/act/modules?verb=pyt:broken&kind=function&lang=text/x-python&$WALL"
  check_body "py syntax error reports invalid-source" "invalid-source" -X POST -H "$PY" --data-binary 'def invoke(i:' "$B/act/modules?verb=pyt:broken2&kind=function&lang=text/x-python&$WALL"
  check_code "py runtime-only error still deploys -> 201" 201 -X POST -H "$PY" --data-binary 'def invoke(i): return nope.y' "$B/act/modules?verb=pyt:rt&kind=function&lang=text/x-python&$WALL"
  check_body "py runtime error surfaces at invoke" "script-error" "$B/act/pyt:rt?input=x"
  # H1 regression: a host error the script CATCHES and replaces must surface as the
  # script's own raise (script-error), not leak the swallowed capability code.
  check_code "deploy py swallow-then-raise -> 201" 201 -X POST -H "$PY" --data-binary 'def invoke(i):
    try:
        compose("nope:nope", i)
    except Exception:
        pass
    raise Exception("after-catch")' "$B/act/modules?verb=pyt:swallow&kind=action&lang=text/x-python&$WALL"
  check_body "py swallowed host error not leaked -> script-error" "script-error" -X POST "$B/act/pyt:swallow" --data 'x'
else
  skip_or_fail_py "Python tier — Python runner unavailable (run scripts/build-py-runner.sh)"
fi

say "Python capability gating + resource bounds (ADR-0025)"
if [ -f "$PYRUNNER" ]; then
  PY='Content-Type: text/x-python'; M="$B/act/modules"
  # Same per-verb gates as a wasm/JS verb — no Python-specific deny-default.
  check_code "deploy pc:nocall (composes; calls= omitted)" 201 -X POST -H "$PY" --data-binary 'def invoke(i): return compose("pyt:echo", i)' "$M?verb=pc:nocall&kind=action&lang=text/x-python&$WALL"
  check_code "py undeclared compose -> 403"          403 -X POST --data 'x' "$B/act/pc:nocall"
  check_body "py undeclared compose -> not-declared" "not-declared" -X POST --data 'x' "$B/act/pc:nocall"
  check_code "deploy pc:cancall (calls=pyt:echo)"    201 -X POST -H "$PY" --data-binary 'def invoke(i): return compose("pyt:echo", i)' "$M?verb=pc:cancall&kind=action&calls=pyt:echo&lang=text/x-python&$WALL"
  check_body "py declared compose runs callee (gated, not blocked)" "py:hey" -X POST --data 'hey' "$B/act/pc:cancall"
  # object data is gated by the grant: object=deny withholds it -> forbidden (403).
  check_code "deploy po:noobj (object=deny)"         201 -X POST -H "$PY" --data-binary 'def invoke(i):
    obj.set("k", "v")
    return "ok"' "$M?verb=po:noobj&kind=action&object=deny&lang=text/x-python&$WALL"
  check_code "py object write denied -> 403"         403 -X POST --data 'x' "$B/act/po:noobj"
  check_body "py object write denied -> forbidden"   "forbidden" -X POST --data 'x' "$B/act/po:noobj"

  # ADR-0033: obj.shape() (dataclass with .properties/.children/.verbs) + obj.set_at.
  JA='Content-Type: application/json'
  check_code "deploy pcat:probe (py obj.shape)"      201 -X POST -H "$PY" --data-binary 'def invoke(i): return ",".join(obj.shape().verbs)' "$M?verb=pcat:probe&kind=action&lang=text/x-python&$WALL"
  check_code "seed object pcat"                      201 -X PUT -H "$JA" -d '{"title":"x"}' "$B/act/pcat"
  check_body "py shape exposes verb names"           "probe" -X POST --data 'x' "$B/act/pcat:probe"
  check_code "deploy psa:writer (py obj.set_at)"     201 -X POST -H "$PY" --data-binary 'def invoke(i):
    obj.set_at("ptgt", "note", i)
    return "ok"' "$M?verb=psa:writer&kind=action&lang=text/x-python&$WALL"
  check_code "py set_at writes a foreign object -> 200" 200 -X POST --data 'hi' "$B/act/psa:writer"
  check_body "the foreign object got the value (py)" "hi" "$B/act/ptgt"

  # Resource bounds: the host fuel/epoch limits bound a hostile script. A tight
  # infinite loop trips the fuel cap (429) or the wall-clock deadline (504).
  check_code "deploy pb:loop (while True)"           201 -X POST -H "$PY" --data-binary 'def invoke(i):
    while True:
        pass' "$M?verb=pb:loop&kind=function&lang=text/x-python"
  check_code_any "py infinite loop bounded -> 504|429" "504|429" --max-time 10 "$B/act/pb:loop?input=x"
  # Unbounded recursion is bounded and CONTAINED. Unlike the JS runner (a wasm
  # StackOverflow trap -> 507), monty's own recursion limit raises a catchable
  # RecursionError first, so this surfaces as script-error (422) — still 422|507.
  check_code "deploy pr:rec (unbounded recursion)"   201 -X POST -H "$PY" --data-binary 'def invoke(i):
    def r(n):
        return r(n+1)+1
    return r(0)' "$M?verb=pr:rec&kind=function&lang=text/x-python&$WALL"
  check_code_any "py deep recursion bounded -> 422|507" "422|507" --max-time 10 "$B/act/pr:rec?input=x"
  check_body "host survives deep-recursion overflow (py)" "Hello, Ada!" "$B/act/hello-py:greet?input=Ada"
  # Oversized source is rejected at UPLOAD (MAX_SOURCE_BYTES) -> 422 invalid-source.
  BIGPY="$RUN_DIR/big-$RESTACT_TEST_PORT.py"
  python3 -c "print('def invoke(i): return i  #' + 'x'*270000)" > "$BIGPY"
  check_code "py oversized source -> 422"            422 -X POST -H "$PY" --data-binary @"$BIGPY" "$M?verb=pb:big&kind=function&lang=text/x-python"
  check_body "py oversized source -> invalid-source" "invalid-source" -X POST -H "$PY" --data-binary @"$BIGPY" "$M?verb=pb:big2&kind=function&lang=text/x-python"
else
  skip_or_fail_py "Python capability/bounds — Python runner unavailable"
fi

say "Object data plane (the noun; ADR-0023, feature data-plane)"
check_code "PUT object data -> 201"        201 -X PUT -H "$JA" -d '{"document":"# Title\n\nbody"}' "$B/act/things/1"
check_code "PUT the same object again (replace) -> 204" 204 -X PUT -H "$JA" -d '{"document":"# Title\n\nbody2"}' "$B/act/things/1"
check_body "GET object data -> JSON"       '"document"' -X GET "$B/act/things/1"
check_body "GET object data value"         'body'       -X GET "$B/act/things/1"
# Typed property values (ADR-0136, feature typed-values): a non-string member keeps its JSON type.
check_body "discovery advertises typed-values"     '"typed-values"' -X GET "$B/.well-known/restact"
check_code "PUT typed members -> 201"              201 -X PUT -H "$JA" -d '{"n":5,"b":true,"a":[1,"x"],"s":"str"}' "$B/act/things/2"
check_body "typed GET: number stays a number"      '"n":5,' -X GET "$B/act/things/2"
check_body "typed GET: array/bool keep their types" '"a":[1,"x"]' -X GET "$B/act/things/2"
check_code "PUT integer beyond 2^53-1 -> 400"      400 -X PUT -H "$JA" -d '{"n":9007199254740993}' "$B/act/things/3x"
check_code "refused typed PUT stored nothing"      404 -X GET "$B/act/things/3x"
check_code "PUT non-object body -> 400"    400 -X PUT -H "$JA" -d '"nope"' "$B/act/things/3"
# A null member removes that property (ADR-0127, feature put-null-removes); a non-null non-string is a typed value (typed-values).
check_body "discovery advertises put-null-removes" '"put-null-removes"' -X GET "$B/.well-known/restact"
check_code "PUT seed null-rule object -> 201"      201 -X PUT -H "$JA" -d '{"a":"1","b":"2"}' "$B/act/nullrule/1"
check_code "PUT {a:9,b:null} -> 204"               204 -X PUT -H "$JA" -d '{"a":"9","b":null}' "$B/act/nullrule/1"
check_body "null rule: a was set"                  '"a":"9"' -X GET "$B/act/nullrule/1"
check_nbody "null rule: b is removed"              '"b"'     -X GET "$B/act/nullrule/1"
check_nbody "null rule: no null is stored"         'null'    -X GET "$B/act/nullrule/1"
check_code "PUT null for an absent property -> 204" 204 -X PUT -H "$JA" -d '{"nope":null}' "$B/act/nullrule/1"
check_code "PUT all-null on a free path -> 201"    201 -X PUT -H "$JA" -d '{"x":null}' "$B/act/nullrule/2"
check_code "all-null PUT created the object"       200 -X GET "$B/act/nullrule/2"
check_code "PUT \$owner null -> 400"               400 -X PUT -H "$JA" -d '{"$owner":null}' "$B/act/nullrule/1"
check_code "PUT non-null non-string is a typed value" 204 -X PUT -H "$JA" -d '{"a":1}' "$B/act/nullrule/1"
check_body "a typed member replaced a"             '"a":1' -X GET "$B/act/nullrule/1"
check_code "GET unknown object -> 404"     404 -X GET "$B/act/things/missing"
# Object policy read-back (?meta=policy; ADR-0031, feature object-policy-read).
# Anonymous owns things/1, so it is the manager and reads the effective $policy;
# $policy still never appears in the plain representation. Unknown facet -> 400.
check_body "GET ?meta=policy effective policy" '"write":["owner"]' -X GET "$B/act/things/1?meta=policy"
check_body "GET ?meta=policy echoes owner"     '"owner":"anonymous"' -X GET "$B/act/things/1?meta=policy"
check_code "GET ?meta=bogus -> 400"        400 -X GET "$B/act/things/1?meta=bogus"
check_code "GET ?meta=policy missing -> 404" 404 -X GET "$B/act/things/missing?meta=policy"
check_header "OPTIONS bare object Allow PUT" "PUT" -X OPTIONS "$B/act/things/1"
# DELETE on a bare object (ADR-0030). Default mode is implicit, so this removes
# only the object's data. Use a dedicated object so the later things/1 checks stand.
check_header "OPTIONS bare object Allow DELETE" "DELETE" -X OPTIONS "$B/act/things/1"
check_code "PUT object to delete -> 201"   201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/things/del"
check_code "DELETE object data -> 204"     204 -X DELETE "$B/act/things/del"
check_code "GET deleted object -> 404"     404 -X GET "$B/act/things/del"
check_code "DELETE missing object -> 404"  404 -X DELETE "$B/act/things/del"

say "Object collection listing (the noun collection; ADR-0028, feature object-listing)"
# GET /act lists the objects with stored data (the one we just PUT shows up); it
# carries each readable object's path + property count, and never the internal
# @shared namespace.
check_body "discovery advertises object-listing" "object-listing" -X GET "$B/.well-known/restact"
check_body "GET /act lists the object we wrote" '"things/1"' -X GET "$B/act"
check_body "GET /act carries a property count"   '"properties"' -X GET "$B/act"
# restact#291/#380: a pageToken is sealed and server-issued. The old bare-path token
# (the last-examined object path) is no longer a token, and a client may not build one.
check_code "GET /act?pageToken=things/1 (client-built) -> 400" 400 -X GET "$B/act?pageToken=things/1"
check_body "and it is invalid-input"             "invalid-input" -X GET "$B/act?pageToken=things/1"
# restact#456 (ADR-0028 L2 and L4): `prefix=P` narrows the listing to the subtree; P is
# empty or ends in '/', and a prefix no object path can begin with is a 400.
check_body "discovery advertises object-listing-prefix" "object-listing-prefix" -X GET "$B/.well-known/restact"
check_body "GET /act?prefix=things/ lists things/1"    '"things/1"' -X GET "$B/act?prefix=things/"
check_nbody "GET /act?prefix=nothing-here/ omits it"   '"things/1"' -X GET "$B/act?prefix=nothing-here/"
check_body "GET /act?prefix=/things/ (one leading slash) lists things/1" '"things/1"' -X GET "$B/act?prefix=/things/"
check_code "GET /act?prefix=//things/ (two leading slashes) -> 400"  400 -X GET "$B/act?prefix=//things/"
check_code "GET /act?prefix=things (no trailing slash) -> 400" 400 -X GET "$B/act?prefix=things"

# restact#750: an object path with a `.` or `..` segment, literal or percent-encoded, is a 400
# invalid-input on every method and in the listing prefix; names that only contain dots stay valid.
# --path-as-is keeps curl from squashing the literal `../` before it leaves the client.
say "Dot segments in an object path are refused (restact#750)"
for P in "dots750/../x" "dots750/./x" "dots750/%2e%2e/x" "dots750/%2E%2E/x" "dots750/%2e%2E/x" "dots750/%2e/x" "dots750/x/.." "dots750/x/%2e%2e"; do
  check_code "PUT /act/$P -> 400" 400 --path-as-is -X PUT -H "$JA" --data-binary '{"k":"v"}' "$B/act/$P"
  check_body "PUT /act/$P is invalid-input" "invalid-input" --path-as-is -X PUT -H "$JA" --data-binary '{"k":"v"}' "$B/act/$P"
  check_code "GET /act/$P -> 400" 400 --path-as-is "$B/act/$P"
  check_code "DELETE /act/$P -> 400" 400 --path-as-is -X DELETE "$B/act/$P"
  check_code "PATCH /act/$P -> 400" 400 --path-as-is -X PATCH -H "$JA" --data-binary '{"k":"v"}' "$B/act/$P"
  check_code "OPTIONS /act/$P -> 400" 400 --path-as-is -X OPTIONS "$B/act/$P"
  check_code "POST /act/$P:go -> 400" 400 --path-as-is -X POST "$B/act/$P:go"
done
for Q in "dots750/../" "dots750/./" "dots750/%2e%2e/" "../" "%2E%2E/"; do
  check_code "GET /act?prefix=$Q -> 400" 400 --path-as-is -X GET "$B/act?prefix=$Q"
done
for N in "a.b" "..." ".hidden" "x..y"; do
  check_code "control: PUT /act/dots750ok/$N -> 201" 201 --path-as-is -X PUT -H "$JA" --data-binary '{"k":"v"}' "$B/act/dots750ok/$N"
  check_code "control: GET /act/dots750ok/$N -> 200" 200 --path-as-is "$B/act/dots750ok/$N"
done
check_code "control: GET /act?prefix=dots750ok/.../ -> 200" 200 -X GET "$B/act?prefix=dots750ok/.../"
# A verb deployed at a dot-segment or `@` object route is refused, and nothing is deployed (#750, #766).
for V in "dots750dep/..:go" "dots750dep/.:go" "dots750dep/../{id}:go" "@shared:put" "@shared/dots750dep/{id}:put"; do
  check_code "deploy $V -> 400" 400 --path-as-is -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=$V&kind=action&$WALL"
  check_body "deploy $V is invalid-input" "invalid-input" --path-as-is -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=$V&kind=action&$WALL"
done
check_code "management GET /act/dots750dep/..:go/code -> 400" 400 --path-as-is "$B/act/dots750dep/..:go/code"
check_code "invoke on an @ object path -> 400" 400 -X POST "$B/act/dots750dep/@x:go"

# An object path is at most 1024 bytes (the bound of an event topic): one byte over is a 400
# invalid-input naming the cap on every method, exactly 1024 is created and deleted.
say "An object path over 1024 bytes is refused"
pcap() { local n="$1" p="pathcap" i; for ((i = ${#p}; i + 64 <= n; i += 64)); do p="$p/$(printf 'y%.0s' $(seq 1 63))"; done; while [ ${#p} -lt "$n" ]; do p="${p}x"; done; printf '%s' "$p"; }
PC_OVER="$(pcap 1025)"; PC_AT="$(pcap 1024)"
check_code "PUT a 1025-byte path -> 400" 400 -X PUT -H "$JA" --data-binary '{"k":"v"}' "$B/act/$PC_OVER"
check_body "PUT a 1025-byte path is invalid-input naming the cap" "1024" -X PUT -H "$JA" --data-binary '{"k":"v"}' "$B/act/$PC_OVER"
check_code "GET a 1025-byte path -> 400" 400 "$B/act/$PC_OVER"
check_code "DELETE a 1025-byte path -> 400" 400 -X DELETE "$B/act/$PC_OVER"
check_code "PATCH a 1025-byte path -> 400" 400 -X PATCH -H "$JA" --data-binary '{"k":"v"}' "$B/act/$PC_OVER"
check_code "control: PUT a 1024-byte path -> 201" 201 -X PUT -H "$JA" --data-binary '{"k":"v"}' "$B/act/$PC_AT"
check_code "control: DELETE a 1024-byte path -> 204" 204 -X DELETE "$B/act/$PC_AT"

say "Object-data capability (component object interface; ADR-0023)"
OP=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
check_code "deploy op/{id}:probe (object+compose)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=op/{id}:probe&kind=action&$WALL"
check_body "component set this -> ok"       "ok"     -X POST --data-binary 'set greeting hello' "$B/act/op/1:probe"
check_body "component get this (persists)"  "hello"  -X POST --data-binary 'get greeting' "$B/act/op/1:probe"
check_body "instance isolation (op/2)"      "<none>" -X POST --data-binary 'get greeting' "$B/act/op/2:probe"
check_body "get-at reads another object"    "hello"  -X POST --data-binary 'getat op/1 greeting' "$B/act/op/2:probe"
check_body "get-at absent -> <none>"        "<none>" -X POST --data-binary 'getat op/9 greeting' "$B/act/op/1:probe"
# Per-property ACL (anonymous is not sub:nobody, so it is denied even as owner).
check_code "declare ACL/final props -> 204" 204 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"locked","acl":{"read":["public"],"write":["sub:nobody"]}},{"name":"secret","acl":{"read":["sub:nobody"],"write":["public"]}},{"name":"once","final":true}]}' "$B/act/op/{id}:probe/props"
check_code "write-ACL denied -> 403"        403 -X POST --data-binary 'set locked x' "$B/act/op/1:probe"
check_body "write-ACL denied is forbidden"  'forbidden' -X POST --data-binary 'set locked x' "$B/act/op/1:probe"
check_body "write secret (public) -> ok"    "ok"     -X POST --data-binary 'set secret hush' "$B/act/op/1:probe"
check_body "read-ACL denied -> <none>"      "<none>" -X POST --data-binary 'get secret' "$B/act/op/1:probe"
check_body "final 1st set -> ok"            "ok"     -X POST --data-binary 'set once a' "$B/act/op/1:probe"
check_code "final 2nd set -> 409"           409 -X POST --data-binary 'set once b' "$B/act/op/1:probe"
# Review C1/C2: the reserved @shared/ namespace is not client-addressable — no
# direct data-plane read/write and no get-at into it (would bypass the ACL).
check_code "data-plane PUT @shared -> 400"  400 -gX PUT -H "$JA" -d '{"x":"pwn"}' "$B/act/@shared/op%2F%7Bid%7D"
check_code "data-plane GET @shared -> 400"  400 -gX GET "$B/act/@shared/op%2F%7Bid%7D"
check_body "get-at into @shared -> <none>"  "<none>" -X POST --data-binary 'getat @shared/op secret' "$B/act/op/1:probe"
# Review C1: the bound `get` and a foreign `get-at` apply the SAME whole-object
# `$policy.read` gate as the data plane — a verb can never read what the caller
# could not. Anonymous owns op/1, so it may set `$policy`; with read:[sub:nobody]
# (which anonymous can't match) both the bound get and the cross-object get-at are
# denied (pre-C1 they leaked the value); reopening to public restores the read.
check_code "C1 lock op/1 \$policy read=nobody -> 204"   204 -gX PUT -H "$JA" -d '{"$policy":{"read":["sub:nobody"]}}' "$B/act/op/1"
check_body "C1 bound get gated by \$policy -> <none>"   "<none>" -X POST --data-binary 'get greeting' "$B/act/op/1:probe"
check_body "C1 foreign get-at gated by \$policy"        "<none>" -X POST --data-binary 'getat op/1 greeting' "$B/act/op/2:probe"
check_code "C1 reopen op/1 \$policy read=public -> 204" 204 -gX PUT -H "$JA" -d '{"$policy":{"read":["public"]}}' "$B/act/op/1"
check_body "C1 bound get readable again"                "hello" -X POST --data-binary 'get greeting' "$B/act/op/1:probe"
# Review C2: function purity — a function (GET) verb may neither mutate observable
# state nor invoke an action, so a GET stays safe/cacheable. Reads still work.
check_code "C2 deploy fpr/{id}:probe (function)"   201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=fpr/{id}:probe&kind=function&$WALL"
check_body "C2 function read ok -> <none>"         "<none>" -X GET "$B/act/fpr/1:probe?input=get%20greeting"
check_code "C2 function write -> 403"              403 -X GET "$B/act/fpr/1:probe?input=set%20greeting%20x"
check_body "C2 write is forbidden-side-effect"     "forbidden-side-effect" -X GET "$B/act/fpr/1:probe?input=set%20greeting%20x"
# A function may not declare a call to an action — refused at deploy (400), so the
# function's advertised call graph stays function-only (the x-restact schema rule).
check_code "C2 deploy fca:act (action callee)"     201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=fca:act&kind=action&$WALL"
check_code "C2 function->action deploy -> 400"     400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=fca:fn&kind=function&calls=fca:act&$WALL"
check_body "C2 deploy code invalid-call-graph"     "invalid-call-graph" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=fca:fn&kind=function&calls=fca:act&$WALL"
# A function MAY declare + compose another function.
check_code "C2 deploy ffn:callee (function)"       201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ffn:callee&kind=function&$WALL"
check_code "C2 deploy ffn:caller (fn, calls fn)"   201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ffn:caller&kind=function&calls=ffn:callee&$WALL"
check_body "C2 function->function compose ok"      "<none>" -X GET "$B/act/ffn:caller?input=call%20ffn:callee%20get%20x"
# Review H-sec1: a shared-scoped property may not be written via the data plane,
# but a VERB may write it (object::set) and it is visible across instances.
check_code "deploy sh/{id}:probe"           201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=sh/{id}:probe&kind=action&$WALL"
check_code "declare shared prop glob -> 204" 204 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"glob","scope":"shared"}]}' "$B/act/sh/{id}:probe/props"
check_code "data-plane PUT shared prop -> 403" 403 -gX PUT -H "$JA" -d '{"glob":"x"}' "$B/act/sh/1"
check_body "verb writes shared glob -> ok"   "ok" -gX POST --data-binary 'set glob G' "$B/act/sh/1:probe"
check_body "shared visible on other instance" "G" -gX POST --data-binary 'get glob' "$B/act/sh/2:probe"
# Review: data-plane GET applies per-property read ACL (greeting public, secret hidden).
check_body "data-plane GET shows public greeting" 'greeting' -gX GET "$B/act/op/1"
# Review H-sec3: per-object byte cap -> 413 (a >1 MiB value is rejected).
python3 -c "import json;print(json.dumps({'big':'x'*1100000}))" > "$RUN_DIR/big-$RESTACT_TEST_PORT.json"
check_code "data-plane PUT >1 MiB -> 413"   413 -gX PUT -H "$JA" --data-binary @"$RUN_DIR/big-$RESTACT_TEST_PORT.json" "$B/act/things/big"
# Request content over a size cap is ONE refusal: 413 `payload-too-large` as a problem document, whether
# the module cap (10 MiB, the host's own check) or the 12 MiB request-body ceiling (axum's) cut it.
# The object cap above keeps its own code, `object-too-large`.
check_body "oversized object keeps object-too-large" 'object-too-large' -gX PUT -H "$JA" --data-binary @"$RUN_DIR/big-$RESTACT_TEST_PORT.json" "$B/act/things/big"
CAPMOD="$RUN_DIR/capmod-$RESTACT_TEST_PORT.bin"; CAPBODY="$RUN_DIR/capbody-$RESTACT_TEST_PORT.bin"
head -c $((10 * 1024 * 1024 + 1)) /dev/zero > "$CAPMOD"
head -c $((12 * 1024 * 1024 + 1)) /dev/zero > "$CAPBODY"
head -c $((10 * 1024 * 1024)) /dev/zero > "$CAPMOD.at"
check_code   "module over the module cap -> 413"            413 -X POST -H 'Content-Type: application/wasm' --data-binary @"$CAPMOD" "$B/act/modules?verb=cap:mod&kind=action&$WALL"
check_body   "module over the cap is payload-too-large"     '"restact_code":"payload-too-large"' -X POST -H 'Content-Type: application/wasm' --data-binary @"$CAPMOD" "$B/act/modules?verb=cap:mod&kind=action&$WALL"
check_nbody  "module-too-large is retired"                  'module-too-large' -X POST -H 'Content-Type: application/wasm' --data-binary @"$CAPMOD" "$B/act/modules?verb=cap:mod&kind=action&$WALL"
check_header "module over the cap is a problem document"    'application/problem+json' -X POST -H 'Content-Type: application/wasm' --data-binary @"$CAPMOD" "$B/act/modules?verb=cap:mod&kind=action&$WALL"
check_code   "upload over the body ceiling -> 413"          413 -X POST -H 'Content-Type: application/wasm' --data-binary @"$CAPBODY" "$B/act/modules?verb=cap:body&kind=action&$WALL"
check_body   "upload over the ceiling is payload-too-large" '"restact_code":"payload-too-large"' -X POST -H 'Content-Type: application/wasm' --data-binary @"$CAPBODY" "$B/act/modules?verb=cap:body&kind=action&$WALL"
check_header "upload over the ceiling is a problem document" 'application/problem+json' -X POST -H 'Content-Type: application/wasm' --data-binary @"$CAPBODY" "$B/act/modules?verb=cap:body&kind=action&$WALL"
check_code   "data-plane PUT over the body ceiling -> 413"  413 -gX PUT -H "$JA" --data-binary @"$CAPBODY" "$B/act/things/capbody"
check_body   "data-plane PUT over the ceiling is payload-too-large" '"restact_code":"payload-too-large"' -gX PUT -H "$JA" --data-binary @"$CAPBODY" "$B/act/things/capbody"
check_code   "control: a module at the cap is not refused for size" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$CAPMOD.at" "$B/act/modules?verb=cap:at&kind=action&$WALL"
rm -f "$CAPMOD" "$CAPBODY" "$CAPMOD.at"
# Review H4: object capability is deny-by-default — `?object=deny` withholds it.
check_code "deploy noobj:probe (object denied)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=noobj:probe&kind=action&object=deny&$WALL"
check_body "object grant withheld -> forbidden" "forbidden" -X POST --data-binary 'set k v' "$B/act/noobj:probe"
# A grant parameter takes only allow or deny: any other value is refused, never read as a grant.
check_code "object=no is refused, not a grant"       400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=strictgrant:no&kind=action&object=no&$WALL"
check_body "the refusal names the parameter"         "object must be 'allow' or 'deny'" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=strictgrant:no&kind=action&object=no&$WALL"
check_code "object=allow is accepted"                201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=strictgrant:yes&kind=action&object=allow&$WALL"
# Review M-sec1: a property name declared by one verb cannot be re-declared by a
# different verb on the same object (deterministic ACL resolution).
check_code "deploy confl:a"                 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=confl:a&kind=action&$WALL"
check_code "deploy confl:b"                 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=confl:b&kind=action&$WALL"
check_code "declare tag on confl:a -> 204"  204 -gX PUT -H "$JA" -d '{"dataProperties":[{"name":"tag"}]}' "$B/act/confl:a/props"
check_code "conflicting tag on confl:b -> 409" 409 -gX PUT -H "$JA" -d '{"dataProperties":[{"name":"tag"}]}' "$B/act/confl:b/props"
# Review M-sec2: reserved $-prefixed names are not client-writable, EXCEPT the two
# documented exceptions $policy (ADR-0031) and $owner, which since ADR-0111 may only
# RESTATE the current owner (ownership is fixed; it can never be assigned).
check_code 'data-plane PUT $reserved -> 400' 400 -gX PUT -H "$JA" -d '{"$created":"now"}' "$B/act/things/1"
# The `@` prefix is reserved the same way: refused 400 invalid-input, null included (a null member
# would otherwise be a removal), the whole PUT refused, and nothing created or changed.
check_code 'data-plane PUT @reserved -> 400'          400 -gX PUT -H "$JA" -d '{"@x":"v"}' "$B/act/atres/new"
check_body 'data-plane PUT @reserved is invalid-input' 'invalid-input' -gX PUT -H "$JA" -d '{"@x":"v"}' "$B/act/atres/new"
check_code 'data-plane PUT @reserved null -> 400'     400 -gX PUT -H "$JA" -d '{"@x":null}' "$B/act/atres/new"
check_code 'refused @ PUT created nothing -> 404'     404 -gX GET "$B/act/atres/new"
check_code 'create atres/1 (ordinary member)'         201 -gX PUT -H "$JA" -d '{"k":"v"}' "$B/act/atres/1"
check_code 'ordinary + @ member refuses the whole PUT' 400 -gX PUT -H "$JA" -d '{"k":"changed","@x":"v"}' "$B/act/atres/1"
check_body 'refused mixed PUT changed nothing'        '"k":"v"' -gX GET "$B/act/atres/1"
check_code 'ordinary + @ null member -> 400'          400 -gX PUT -H "$JA" -d '{"k":null,"@x":null}' "$B/act/atres/1"
check_body 'refused null PUT removed nothing'         '"k":"v"' -gX GET "$B/act/atres/1"
check_code 'a non-leading @ stays an ordinary name'   201 -gX PUT -H "$JA" -d '{"a@b":"1"}' "$B/act/atres/2"
check_code 'declare @x on confl:a -> 400'             400 -gX PUT -H "$JA" -d '{"dataProperties":[{"name":"@x"}]}' "$B/act/confl:a/props"
check_code 'declare $x on confl:a -> 400 (control)'   400 -gX PUT -H "$JA" -d '{"dataProperties":[{"name":"$x"}]}' "$B/act/confl:a/props"
# Dedicated object, so a failure here can't lock anonymous out elsewhere.
check_code 'create xfer/1 (anonymous owns)'        201 -gX PUT -H "$JA" -d '{"k":"v"}' "$B/act/xfer/1"
check_code 'data-plane PUT $owner (give-away) -> 403' 403 -gX PUT -H "$JA" -d '{"$owner":"newowner"}' "$B/act/xfer/1"
check_code 'data-plane PUT $owner (restate owner) -> 204' 204 -gX PUT -H "$JA" -d '{"$owner":"anonymous"}' "$B/act/xfer/1"
# compose + data must not deadlock: dlk:a composes dlk:b; both write object "dlk".
check_code "deploy dlk:a (calls dlk:b)"     201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=dlk:a&kind=action&calls=dlk:b&$WALL"
check_code "deploy dlk:b"                   201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=dlk:b&kind=action&$WALL"
check_body "compose+data: no deadlock"      "ok"  --max-time 15 -X POST --data-binary 'call dlk:b set x 1' "$B/act/dlk:a"
check_body "nested write persisted"         "1"   --max-time 15 -X POST --data-binary 'get x' "$B/act/dlk:a"
check_body "discovery advertises object-data" "object-data-access" "$B/.well-known/restact"

say "restact-sdk object + event worlds (obj-probe-sdk: plugin-object-event; ADR-0036, restact#233)"
OPS=examples/obj-probe-sdk/target/wasm32-wasip2/release/obj_probe_sdk.wasm
check_code "deploy ops/{id}:probe (SDK, object+event)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OPS" "$B/act/modules?verb=ops/{id}:probe&kind=action&event=allow&$WALL"
check_body "SDK world is plugin-object-event"  'plugin-object-event' -X GET "$B/act/ops/{id}:probe/meta"
check_body "SDK set this -> ok"                'ok'      -X POST --data-binary 'set greeting hello' "$B/act/ops/1:probe"
check_body "SDK get this"                      'hello'   -X POST --data-binary 'get greeting' "$B/act/ops/1:probe"
check_body "SDK get-at another object"         'hello'   -X POST --data-binary 'getat ops/1 greeting' "$B/act/ops/2:probe"
check_body "SDK set-at another object"         'ok'      -X POST --data-binary 'setat ops/2 note n' "$B/act/ops/1:probe"
check_body "SDK set-at is visible via get-at"  'n'       -X POST --data-binary 'getat ops/2 note' "$B/act/ops/1:probe"
check_body "SDK self path is the concrete one" 'ops/1'   -X POST --data-binary 'path' "$B/act/ops/1:probe"
check_body "SDK shape lists the property"      'greeting' -X POST --data-binary 'shape' "$B/act/ops/1:probe"
check_body "SDK query lists a sibling"         'ops/2'   -X POST --data-binary 'query ops/' "$B/act/ops/1:probe"
check_body "SDK caller is anonymous here"      'true'    -X POST --data-binary 'anon' "$B/act/ops/1:probe"
check_code "SDK publish -> 200"                200       -X POST --data-binary 'publish ops/1 pinged {"sdk":1}' "$B/act/ops/1:probe"
check_body "SDK publish reached the replay ring (event name)" 'event: pinged' -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' -m 2 "$B/act/ops/1"
check_body "SDK publish reached the replay ring (payload)"    '"verb":"ops/{id}:probe"},"sdk":1}' -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' -m 2 "$B/act/ops/1"

say "Object policy + inheritance + accessor dispatch (ADR-0031)"
# --- Object-level read gate via $policy (the one client-writable $-field) ------
check_code "PUT priv/1 data -> 201"             201 -X PUT -H "$JA" -d '{"x":"1"}' "$B/act/priv/1"
check_body "GET priv/1 public-read shows x"     '"x"' -X GET "$B/act/priv/1"
check_code 'set $policy read=nobody -> 204'     204 -X PUT -H "$JA" -d '{"$policy":{"read":["sub:nobody"]}}' "$B/act/priv/1"
check_code "GET priv/1 read-denied -> 404"      404 -X GET "$B/act/priv/1"
# $policy is never part of the representation (reopen read, confirm it's hidden).
check_code 'reopen $policy read=public -> 204'  204 -X PUT -H "$JA" -d '{"$policy":{"read":["public"]}}' "$B/act/priv/1"
PRIV="$(curl -gs "$B/act/priv/1")"
case "$PRIV" in *'$policy'*|*'$owner'*) bad "repr leaks a system field: $PRIV" ;; *'"x"'*) ok "repr excludes \$policy/\$owner (got: $PRIV)" ;; *) bad "GET priv/1 unexpected: $PRIV" ;; esac
check_code 'malformed $policy matcher -> 400'   400 -X PUT -H "$JA" -d '{"$policy":{"read":["team:x"]}}' "$B/act/priv/1"
# --- Object-level write + delete gates ----------------------------------------
check_code "PUT wg/1 data -> 201"               201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/wg/1"
check_code 'lock $policy write=nobody -> 204'   204 -X PUT -H "$JA" -d '{"$policy":{"read":["public"],"write":["sub:nobody"]}}' "$B/act/wg/1"
check_code "undeclared write now denied -> 403" 403 -X PUT -H "$JA" -d '{"b":"2"}' "$B/act/wg/1"
check_code "PUT dg/1 data -> 201"               201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/dg/1"
check_code 'lock $policy delete=nobody -> 204'  204 -X PUT -H "$JA" -d '{"$policy":{"read":["public"],"delete":["sub:nobody"]}}' "$B/act/dg/1"
check_code "DELETE dg/1 denied -> 403"          403 -X DELETE "$B/act/dg/1"
# --- Property value inheritance (ADR-0031): inheritance ENRICHES an existing
#     object's unset declared properties; it must NOT make a never-created path
#     readable (existence == has its own stored data, consistent with GET /act) ----
check_code "deploy cfg:init (action)"           201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=cfg:init&kind=action&$WALL"
check_code "declare inherit props on cfg -> 204" 204 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"theme","inherit":true,"default":"D"},{"name":"lang","inherit":true,"default":"en"},{"name":"plain"}]}' "$B/act/cfg:init/props"
check_body "verb sets theme on cfg -> ok"       "ok"   -X POST --data-binary 'set theme blue' "$B/act/cfg:init"
check_body "verb sets plain on cfg -> ok"       "ok"   -X POST --data-binary 'set plain P' "$B/act/cfg:init"
# A never-created instance is ABSENT even though `theme`/`lang` would inherit — an
# inheritable default/ancestor value must not resurrect a phantom path (the bug).
check_code "phantom cfg/1 (no data) -> 404 despite inherit" 404 -X GET "$B/act/cfg/1"
check_code "PUT cfg/1 local data -> 201"        201 -X PUT -H "$JA" -d '{"own":"x"}' "$B/act/cfg/1"
check_body "existing cfg/1 inherits theme=blue" 'blue' -X GET "$B/act/cfg/1"
check_body "existing cfg/1 inherits lang default" 'en'  -X GET "$B/act/cfg/1"
CFG1="$(curl -gs "$B/act/cfg/1")"
case "$CFG1" in *'plain'*) bad "non-inherit 'plain' leaked to child: $CFG1" ;; *) ok "non-inherit property does not inherit (got: $CFG1)" ;; esac
check_code "PUT cfg/2 local theme=red -> 201"   201 -X PUT -H "$JA" -d '{"theme":"red"}' "$B/act/cfg/2"
check_body "child cfg/2 local override wins"    'red'  -X GET "$B/act/cfg/2"
check_code "PUT cfg/9 local data -> 201"        201 -X PUT -H "$JA" -d '{"own":"y"}' "$B/act/cfg/9"
check_body "sibling cfg/9 still inherits blue"  'blue' -X GET "$B/act/cfg/9"
check_code "deploy sh2:p (shared+inherit clash)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=sh2:p&kind=action&$WALL"
check_code "inherit on shared scope -> 400"     400 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"g","scope":"shared","inherit":true}]}' "$B/act/sh2:p/props"
# --- Accessor dispatch (on by default): GET->get, POST->create ----------------
check_code "GET acc/1 (no accessor, no data) -> 404" 404 -X GET "$B/act/acc/1"
check_code "POST acc/1 (no create accessor) -> 405"  405 -X POST -d 'x' "$B/act/acc/1"
check_code "deploy acc/{id}:get (function)"     201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=acc/{id}:get&kind=function&$WALL"
check_body "GET acc/1 dispatches to :get"       '3' -X GET "$B/act/acc/1?input=a%20b%20c"
check_code "deploy acc/{id}:create (action)"    201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=acc/{id}:create&kind=action&$WALL"
check_body "POST acc/1 dispatches to :create"   'ok' -X POST --data-binary 'set k v' "$B/act/acc/1"
check_header "OPTIONS acc/1 Allow includes POST" "POST" -X OPTIONS "$B/act/acc/1"
# Accessor's execute policy OVERRIDES the baseline $policy read gate (layering).
check_code "PUT ovr/1 data -> 201"              201 -X PUT -H "$JA" -d '{"x":"1"}' "$B/act/ovr/1"
check_code 'ovr/1 $policy read=nobody -> 204'   204 -X PUT -H "$JA" -d '{"$policy":{"read":["sub:nobody"]}}' "$B/act/ovr/1"
check_code "GET ovr/1 stored read gated -> 404" 404 -X GET "$B/act/ovr/1"
check_code "deploy ovr/{id}:get (function)"     201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=ovr/{id}:get&kind=function&$WALL"
check_body "GET ovr/1 accessor overrides gate"  '2' -X GET "$B/act/ovr/1?input=a%20b"
# --- Deploy-time accessor name/kind validation --------------------------------
check_code "deploy x:get as action -> 400"      400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=x:get&kind=action&$WALL"
check_code "deploy x:create as function -> 400" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=x:create&kind=function&$WALL"
# --- Discovery advertises the new features ------------------------------------
check_body "discovery advertises object-policy"        '"object-policy"' "$B/.well-known/restact"
check_body "discovery advertises property-inheritance" '"property-inheritance"' "$B/.well-known/restact"
check_body "discovery advertises property-max-bytes" '"property-max-bytes"' "$B/.well-known/restact"
check_body "discovery advertises accessor dispatch"    '"bare-path-accessor-dispatch"' "$B/.well-known/restact"
check_body "discovery advertises accessorDispatch flag" '"accessorDispatch":true' "$B/.well-known/restact"
check_json "discovery advertises idempotency-key" "'idempotency-key' in d['service']['features']" "$B/.well-known/restact"

say "Caller identity (ambient; ADR-0027) — anonymous on this host"
IDP=examples/identity-probe/target/wasm32-wasip1/release/identity_probe.wasm
check_code "deploy who:me (plugin-identity)"  201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$IDP" "$B/act/modules?verb=who:me&kind=action&$WALL"
check_body "anonymous subject -> anonymous"   "anonymous" -X POST --data-binary 'whoami' "$B/act/who:me"
check_body "anonymous is-anonymous -> true"   "true"      -X POST --data-binary 'anon'   "$B/act/who:me"
# MIN-14: scope the world check to the who:me ENTRY (a whole-document substring
# would pass if ANY verb had the identity world).
check_json "who:me world is plugin-identity (scoped)" \
  "any(v['route']=='who:me' and v['verb']['capabilities']['world']=='plugin-identity' for v in d['verbs'])" \
  "$B/.well-known/restact"
check_body "discovery advertises caller-identity" "caller-identity" "$B/.well-known/restact"
# ADR-0173: identities are pairwise by default, so the kind token is advertised with caller-identity, the real
# identity is not, and set-subject (for prop: matchers) is offered.
check_body "discovery advertises identity-subject-kind" '"identity-subject-kind"' "$B/.well-known/restact"
check_body "discovery advertises object-set-subject" '"object-set-subject"' "$B/.well-known/restact"
check_nbody "discovery does not advertise identity-real by default" '"identity-real"' "$B/.well-known/restact"
# identity.groups() (ADR-0027 addendum): advertised as its own token so a client
# can probe before depending on it; anonymous has no groups -> empty list.
check_body "discovery advertises caller-groups" "caller-groups" "$B/.well-known/restact"
# Presentation verbs (ADR-0056): the token, and a UI-producing function tagged role "view".
check_body "discovery advertises presentation-verbs" "presentation-verbs" "$B/.well-known/restact"
check_code "deploy pv:homeView (ui+json function)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=pv:homeView&kind=function&produces=application%2Fvnd.restact.ui%2Bjson&$WALL"
# restact#279: only a function may answer with the UI type, compared by type and subtype.
check_code "deploy pv:actView (ui+json action) -> 400" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=pv:actView&kind=action&produces=Application%2FVnd.Restact.UI%2BJSON%3B%20charset%3Dutf-8&$WALL"
check_body "the ui+json action refusal names produces" '"detail":"produces names' -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=pv:actView&kind=action&produces=application%2Fvnd.restact.ui%2Bjson&$WALL"
check_code "the refused pv:actView is not deployed" 404 -X POST --data-binary x "$B/act/pv:actView"
# #977: the strict CSP covers EVERY verb output type; a script-capable non-HTML type is also forced to
# download; text/html in any case stays inline. Same word-count component, different `produces`.
CSP977="default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox"
csp977_cell() { # <route-suffix> <produces (url-encoded)> <want-attachment: yes|no> <label>
  local r="csp977:$1" q="$2" att="$3" label="$4" hdrs
  check_code "deploy $r ($label) -> 201" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=$r&kind=function&produces=$q&$WALL"
  hdrs="$(curl -gs -o /dev/null -D - "$B/act/$r" | tr -d '\r' | tr 'A-Z' 'a-z')"
  case "$hdrs" in *"x-content-type-options: nosniff"*) ok "$label has nosniff" ;; *) bad "$label lacked nosniff" ;; esac
  case "$hdrs" in *"content-security-policy: $CSP977"*) ok "$label has the strict CSP" ;; *) bad "$label lacked the strict CSP (#977)" ;; esac
  case "$att:$hdrs" in
    yes:*"content-disposition: attachment"*) ok "$label is forced to download" ;;
    yes:*) bad "$label is script-capable but not forced to download (#977)" ;;
    no:*"content-disposition"*) bad "$label must stay inline but has Content-Disposition" ;;
    *) ok "$label stays inline" ;;
  esac
}
csp977_cell svg   'image%2Fsvg%2Bxml'                   yes "svg output"
csp977_cell xhtml 'application%2Fxhtml%2Bxml'           yes "xhtml output"
csp977_cell atom  'application%2Fatom%2Bxml'            yes "atom (+xml) output"
csp977_cell upper 'TEXT%2FHTML'                         no  "uppercase TEXT/HTML output"
csp977_cell mixed 'Text%2FHtml%3Bcharset%3DUTF-8'       no  "mixed-case Text/Html;charset output"
csp977_cell json  'application%2Fjson'                  no  "json output"
check_json "pv:homeView tagged role view" \
  "any(v['route']=='pv:homeView' and v['verb'].get('role')=='view' for v in d['verbs'])" \
  "$B/.well-known/restact"
# identity.invoker() (ADR-0084): the frame-originator accessor, deny-by-default
# behind a deploy-time grant. Just the discovery token here — the full grant
# matrix (unswitched-equals-subject, non-re-anchor, ungranted -> 403, per-frame
# grant, the descriptor field) is in-crate + conformance coverage.
check_body "discovery advertises identity-invoker" "identity-invoker" "$B/.well-known/restact"
check_code "anonymous groups -> 200 (empty)" 200 -X POST --data-binary 'groups' "$B/act/who:me"
# Per-instance `prop:` matcher (ADR-0042) — advertised; the authenticated
# addressee scenario is covered by the in-crate + conformance suites.
check_body "discovery advertises prop-matchers" "prop-matchers" "$B/.well-known/restact"
# Wildcard compose targets (ADR-0043) + runs-as-owner (ADR-0044) — advertised;
# the JS end-to-end veto shape is covered by the in-crate + conformance suites.
check_body "discovery advertises compose-patterns" "compose-patterns" "$B/.well-known/restact"
check_body "discovery advertises runs-as-owner" "runs-as-owner" "$B/.well-known/restact"

say "Docs render (object capability + data plane + produces; the examples seed bundle deploys docs:renderHTML/renderPDF)"
# Renders a committed fixture of fixed size, never a live docs/*.md page, so a prose edit
# can neither change this verdict nor push the render past the verb deadline (restact#372).
RENDER_FIXTURE=scripts/fixtures/docs/render-sample.md
if curl -gs "$B/.well-known/restact" | grep -q 'docs:renderHTML' && [ -f "$RENDER_FIXTURE" ]; then
  RENDER_DOC=$(python3 -c "import json,sys; print(json.dumps({'document': open(sys.argv[1]).read()}))" "$RENDER_FIXTURE")
  check_code "seed render fixture -> 201" 201 -X PUT -H "$JA" -d "$RENDER_DOC" "$B/act/docs/render-sample"
  check_header "rendered docs are text/html" "text/html" -X GET "$B/act/docs/render-sample:renderHTML"
  check_body   "rendered docs contain h1"    "<h1"        -X GET "$B/act/docs/render-sample:renderHTML"
  # Review H-sec2: hardening headers + URL-scheme sanitization on rendered HTML.
  check_header "render has nosniff"            "nosniff"  -X GET "$B/act/docs/render-sample:renderHTML"
  check_header "render has CSP"                "content-security-policy" -X GET "$B/act/docs/render-sample:renderHTML"
  check_code "seed XSS doc -> 201"             201 -X PUT -H "$JA" -d '{"document":"[a](javascript:alert(1)) ![b](data:text/html,evil) [c](vbscript:x)"}' "$B/act/docs/xss"
  check_body "dangerous URL schemes neutralized to #" 'href="#"' -X GET "$B/act/docs/xss:renderHTML"
  check_body "no live javascript: scheme in output" 'src="#"' -X GET "$B/act/docs/xss:renderHTML"
  # renderPDF: a second accessor on `docs` producing a different media type.
  check_header "rendered PDF is application/pdf" "application/pdf" -X GET "$B/act/docs/render-sample:renderPDF"
  check_body   "PDF output is a valid PDF"        "%PDF-1." -X GET "$B/act/docs/render-sample:renderPDF"
else
  echo "  (skip) docs renderer unavailable — docs:renderHTML not advertised (render-html wasm not built)"
fi

say "Discovery & OPTIONS"
check_body "discovery advertises composition" "composition" "$B/.well-known/restact"
check_body "discovery advertises data-properties" "data-properties" "$B/.well-known/restact"
# Discovery-advertised OpenAPI (ADR-0054): the location + feature token, the
# generated document, a deployed verb's route under `paths`, and a 304.
check_body "discovery advertises service.openapi"    '"openapi":"/openapi.json"' "$B/.well-known/restact"
check_body "discovery advertises openapi-document"   '"openapi-document"'        "$B/.well-known/restact"
check_body "GET /openapi.json is OpenAPI 3.1"        '"openapi":"3.1.0"'         "$B/openapi.json"
check_body "openapi paths list a deployed verb"      '"/act/text:wc2"'            "$B/openapi.json"
check_body "openapi operation carries x-restact-verb" '"x-restact-verb"'         "$B/openapi.json"
# Verb schemas (ADR-0137, restact#808): token, declare -> discovery -> /openapi.json, malformed -> 400.
check_body "discovery advertises verb-schemas"       '"verb-schemas"'            "$B/.well-known/restact"
check_code "deploy with input_schema"                201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=schemasmoke:v&kind=function&$WALL&input_schema=%7B%22type%22%3A%22object%22%2C%22properties%22%3A%7B%22n%22%3A%7B%22type%22%3A%22integer%22%7D%7D%7D"
check_json "discovery entry inputSchema equals the declared value" \
  "next(v['verb'] for v in d['verbs'] if v['route'] == 'schemasmoke:v').get('inputSchema') == {'type':'object','properties':{'n':{'type':'integer'}}}" \
  "$B/.well-known/restact"
check_json "openapi operation body schema \$refs the declared schema (properties.n integer)" \
  "d['components']['schemas'][d['paths']['/act/schemasmoke:v']['get']['requestBody']['content']['application/json']['schema']['\$ref'].rsplit('/',1)[-1]]['properties']['n'] == {'type':'integer'}" \
  "$B/openapi.json"
check_code "malformed input_schema -> 400"           400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=schemasmokebad:v&kind=function&$WALL&input_schema=%7B"
OAPI_ETAG="$(curl -gs -o /dev/null -D - "$B/openapi.json" | awk 'tolower($1)=="etag:"{print $2}' | tr -d '\r')"
check_code "openapi.json If-None-Match match -> 304" 304 -X GET -H "If-None-Match: $OAPI_ETAG" "$B/openapi.json"
# Operator-supplied OpenAPI base merge (ADR-0055): the host was started with
# RESTACT_OPENAPI_SPEC pointed at the sample library base document, so the merged
# document must carry the base's data-plane path ALONGSIDE the live verb route
# (the existing assert above), and info.x-restact must still be the LIVE service
# config — never the base file's own claim — matching discovery byte for byte.
check_body "openapi merges base data-plane path"     '"/act/library/book/{id}"'  "$B/openapi.json"
check_body "openapi still lists a deployed verb"     '"/act/text:wc2"'           "$B/openapi.json"
if command -v python3 >/dev/null 2>&1; then
  OAPI_BODY="$(curl -gs "$B/openapi.json")"
  DISC_BODY="$(curl -gs "$B/.well-known/restact")"
  if OAPI_BODY="$OAPI_BODY" DISC_BODY="$DISC_BODY" python3 -c '
import json, os, sys
o = json.loads(os.environ["OAPI_BODY"])
d = json.loads(os.environ["DISC_BODY"])
sys.exit(0 if o["info"]["x-restact"]["version"] == d["service"]["version"] else 1)
'; then
    ok "openapi info.x-restact.version matches discovery service.version (overwrite proof)"
  else
    bad "openapi info.x-restact.version does not match discovery service.version"
  fi
else
  echo "  (skip) x-restact/discovery version match — python3 unavailable"
fi
# The discovery document must validate against the companion x-restact schema
# (serviceConfig + per-verb descriptors).
if command -v python3 >/dev/null 2>&1 && python3 -c 'import jsonschema, referencing' >/dev/null 2>&1; then
  if curl -gs "$B/.well-known/restact" | python3 openapi/scripts/check_discovery.py; then
    ok "discovery validates against x-restact schema"
  else
    bad "discovery failed x-restact schema validation"
  fi
else
  echo "  (skip) discovery schema check — python3 + jsonschema/referencing unavailable"
fi
# OPTIONS reports each verb's method (function=GET, action=POST).
check_code   "OPTIONS function -> 204"   204    -X OPTIONS "$B/act/text:wc2"
check_header "OPTIONS function Allow GET" "GET"  -X OPTIONS "$B/act/text:wc2"
check_header "OPTIONS function Allow HEAD" "HEAD" -X OPTIONS "$B/act/text:wc2"
check_code   "HEAD function -> 200"      200    -I "$B/act/text:wc2?input=count%20a"
check_header "HEAD function carries ETag" "etag"  -I "$B/act/text:wc2?input=count%20a"
check_code   "OPTIONS action -> 204"     204    -X OPTIONS "$B/act/demo:run"
check_header "OPTIONS action Allow POST" "POST" -X OPTIONS "$B/act/demo:run"
_AACT="$(_allow_of -X OPTIONS "$B/act/demo:run")"
case "$_AACT" in ""|*GET*|*HEAD*) bad "OPTIONS action Allow names GET or HEAD, or is absent ('$_AACT')";; *) ok "OPTIONS action Allow names neither GET nor HEAD";; esac
check_code   "OPTIONS unknown -> 404"    404    -X OPTIONS "$B/act/no:such"

# ---- BEGIN delegated tokens (ADR-0109, Task 6) -----------------------------------------
# The ADR's four spike assertions (exchange, revocation, read-only, stamp). Delegation
# needs a signing secret, which the anonymous host above does not have, so this section
# starts a SECOND host with RESTACT_JWT_SECRET on its own port (RESTACT_SPIKE_DELEG_PORT,
# default RESTACT_TEST_PORT+1, so one RESTACT_TEST_PORT per session keeps parallel runs apart;
# restact#596) and stops it by PID. Skips without openssl or python3.
echo
say "Delegated tokens (ADR-0109)"
if ! command -v openssl >/dev/null 2>&1 || ! command -v python3 >/dev/null 2>&1; then
  echo "  (skip) delegated tokens — openssl and python3 are required"
else
  DB="http://127.0.0.1:$DPORT"
  DSECRET="spike-deleg-secret-$$-padding-to-32-bytes"
  d_b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
  d_mint() {
    local exp h p sig
    exp=$(( $(date +%s) + 3600 ))
    h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | d_b64url)
    p=$(printf '%s' "{\"sub\":\"$1\",\"exp\":$exp}" | d_b64url)
    sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$DSECRET" -binary | d_b64url)
    printf '%s.%s.%s' "$h" "$p" "$sig"
  }
  DA="$(d_mint alice)"; DBOB="$(d_mint bob)"
  DLOG="$RUN_DIR/deleg.log"
  test_host_kill_port "$DPORT"   # reap a leftover delegation host from an interrupted run (different secret)
  test_host_preflight "$DPORT" 'restactd*' "$DPORT_KNOB"   # re-checked: the port may have been taken since the start
  secondary_env deleg
  env ${SECONDARY_ENV[@]+"${SECONDARY_ENV[@]}"} RESTACT_BIND="127.0.0.1:$DPORT" RESTACT_JWT_SECRET="$DSECRET" ./target/debug/restactd >"$DLOG" 2>&1 &
  DHOST=$!
  for _ in $(seq 1 600); do curl -sf "$DB/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  d_json() { python3 -c "import sys,json; d=json.load(sys.stdin); print($1)" 2>/dev/null; }
  d_status() { curl -gs -o /dev/null -w '%{http_code}' "$@"; }
  if ! curl -sf "$DB/healthz" >/dev/null 2>&1; then
    bad "delegation host did not start on :$DPORT"
  else
    for _E in "/act/tokens/grants::POST, GET, HEAD, OPTIONS" "/act/tokens/grants/no-such-grant::GET, HEAD, PATCH, DELETE, OPTIONS" \
              "/act/tokens/exchange::POST, OPTIONS" "/act/tokens/grants/redeem::POST, OPTIONS"; do
      _check_1173 "$DB" "${_E%%::*}" "${_E##*::}" no-store
    done
    check_json "discovery advertises delegated-tokens when signing is possible" \
      "'delegated-tokens' in d['service']['features'] and d['service']['delegation']['revocationLatencySeconds'] == 0" \
      "$DB/.well-known/restact"
    # Pairwise caller identity (ADR-0173): an authenticated caller reads a 43-character base64url identifier that is
    # not its name, a second caller reads another one, and the same caller reads the same one again.
    curl -gs -o /dev/null -X PUT -H "Authorization: Bearer $DA" -H "Content-Type: application/json" --data-binary "{}" "$DB/act/pwspike"   # the default binding mode deploys onto an existing object
    check_code "deploy who:me for the authenticated identity probe" 201 -X POST -H "Authorization: Bearer $DA" \
      -H 'Content-Type: application/wasm' --data-binary @"$IDP" "$DB/act/modules?verb=pwspike:me&kind=action&exec=public&$WALL"
    check_body "advertises per-call compute" '"invocation-compute-units"' "$DB/.well-known/restact"
    if curl -gfsS -D - -o /dev/null -X POST -H "Authorization: Bearer $DA" -H 'Prefer: restact-compute-units' \
         --data-binary whoami "$DB/act/pwspike:me" >"$RUN_DIR/compute.headers" &&
       grep -Eqi '^restact-compute-units: [0-9]+[[:space:]]*$' "$RUN_DIR/compute.headers" &&
       grep -Eqi '^cache-control: no-store[[:space:]]*$' "$RUN_DIR/compute.headers"; then
      ok "the owner gets the measured units with no-store"
    else
      bad "the owner did not get the compute report"
    fi
    PW_A="$(curl -gs -X POST -H "Authorization: Bearer $DA" --data-binary whoami "$DB/act/pwspike:me")"
    PW_B="$(curl -gs -X POST -H "Authorization: Bearer $DBOB" --data-binary whoami "$DB/act/pwspike:me")"
    printf '%s' "$PW_A" | grep -Eq '^[A-Za-z0-9_-]{43}$' && ok "authenticated subject is 43 characters of base64url" \
      || bad "authenticated subject is not a 43-character pairwise identifier (got: $PW_A)"
    [ "$PW_A" != alice ] && [ "$PW_A" != "$PW_B" ] && [ "$(curl -gs -X POST -H "Authorization: Bearer $DA" --data-binary whoami "$DB/act/pwspike:me")" = "$PW_A" ] \
      && ok "pairwise identifiers: stable per caller, different between callers, not the name" \
      || bad "pairwise identifiers: alice read '$PW_A', bob '$PW_B'"
    check_json "discovery advertises identity-subject-kind and object-set-subject, not identity-real" \
      "{'identity-subject-kind','object-set-subject'} <= set(d['service']['features']) and 'identity-real' not in d['service']['features']" \
      "$DB/.well-known/restact"
    curl -gs -o /dev/null -X PUT -H "Authorization: Bearer $DA" -H 'Content-Type: application/json' \
      --data-binary '{"s":"v","$policy":{"read":["owner"],"write":["owner"]}}' "$DB/act/dgspike/priv"
    # A caller who may not read an object gets the same answer from every data-plane method as for
    # an absent object (404); one who may read it but not change it gets 403.
    curl -gs -o /dev/null -X PUT -H "Authorization: Bearer $DA" -H 'Content-Type: application/json' \
      --data-binary '{"s":"v","$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}}' "$DB/act/dgspike/ro"
    BH=(-H "Authorization: Bearer $DBOB")
    check_code "unreadable object: GET is 404" 404 "${BH[@]}" "$DB/act/dgspike/priv"
    check_code "unreadable object: DELETE is 404 like GET" 404 -X DELETE "${BH[@]}" "$DB/act/dgspike/priv"
    check_code "unreadable object: PUT is 404 like GET" 404 -X PUT "${BH[@]}" -H 'Content-Type: application/json' \
      --data-binary '{"s":"mine"}' "$DB/act/dgspike/priv"
    PA="$(d_status -X PATCH "${BH[@]}" -H 'Content-Type: application/json' --data-binary '{"s":"mine"}' "$DB/act/dgspike/absent")"
    PP="$(d_status -X PATCH "${BH[@]}" -H 'Content-Type: application/json' --data-binary '{"s":"mine"}' "$DB/act/dgspike/priv")"
    [ "$PA" = "$PP" ] && ok "unreadable object: PATCH answers as for an absent object (HTTP $PP)" \
      || bad "unreadable object: PATCH answered $PP, an absent object $PA"
    # A binary (non-JSON) PUT is answered as the JSON PUT is: 404, with the same problem body.
    check_code "unreadable object: binary PUT is 404 like GET" 404 -X PUT "${BH[@]}" \
      -H 'Content-Type: application/octet-stream' --data-binary 'bob-bytes' "$DB/act/dgspike/priv"
    UJ="$(curl -gs -X PUT "${BH[@]}" -H 'Content-Type: application/json' --data-binary '{"s":"mine"}' "$DB/act/dgspike/priv")"
    UB="$(curl -gs -X PUT "${BH[@]}" -H 'Content-Type: application/octet-stream' --data-binary 'bob-bytes' "$DB/act/dgspike/priv")"
    [ -n "$UJ" ] && [ "$UJ" = "$UB" ] && ok "unreadable object: binary PUT body matches the JSON PUT body" \
      || bad "unreadable object: binary PUT body differs from the JSON PUT body ($UB vs $UJ)"
    check_code "readable but not writable: binary PUT is 403" 403 -X PUT "${BH[@]}" \
      -H 'Content-Type: application/octet-stream' --data-binary 'bob-bytes' "$DB/act/dgspike/ro"
    check_code "unreadable object: still there for the owner" 200 -H "Authorization: Bearer $DA" "$DB/act/dgspike/priv"
    check_code "readable object: GET is 200" 200 "${BH[@]}" "$DB/act/dgspike/ro"
    # A JSON body that repeats a member name, at any depth, is refused 400 after authentication
    # and before the caller's authority is looked at (so a caller who may not write gets 400, not
    # 403); an anonymous mutation on this auth-configured host is 401 with the body unread. Nothing
    # is stored.
    IJ_CT=(-H 'Content-Type: application/json')
    check_body "repeated member: top-level repeat is invalid-input" '"restact_code":"invalid-input"' -X PUT \
      -H "Authorization: Bearer $DA" "${IJ_CT[@]}" --data-binary '{"s":"a","s":"b"}' "$DB/act/dgspike/ijson"
    check_code "repeated member: nested repeat is 400" 400 -X PUT \
      -H "Authorization: Bearer $DA" "${IJ_CT[@]}" --data-binary '{"s":"a","$policy":{"read":["owner"],"read":["public"]}}' "$DB/act/dgspike/ijson"
    check_code "repeated member: an anonymous caller gets 401 (body not read)" 401 -X PUT \
      "${IJ_CT[@]}" --data-binary '{"s":"a","s":"b"}' "$DB/act/dgspike/ijson"
    check_code "repeated member: an authenticated caller who may not write gets 400, not 403" 400 -X PUT "${BH[@]}" \
      "${IJ_CT[@]}" --data-binary '{"s":"a","s":"b"}' "$DB/act/dgspike/ro"
    check_code "repeated member: nothing was stored" 404 -H "Authorization: Bearer $DA" "$DB/act/dgspike/ijson"
    check_code "repeated member: the control without a repeat is stored" 201 -X PUT \
      -H "Authorization: Bearer $DA" "${IJ_CT[@]}" --data-binary '{"s":"a","$policy":{"read":["owner"]}}' "$DB/act/dgspike/ijson"
    check_code "readable but not deletable: DELETE is 403" 403 -X DELETE "${BH[@]}" "$DB/act/dgspike/ro"
    check_code "readable but not writable: PUT is 403" 403 -X PUT "${BH[@]}" -H 'Content-Type: application/json' \
      --data-binary '{"s":"mine"}' "$DB/act/dgspike/ro"
    # This host signs tokens, so it defaults to strict object binding (restact#282): a verb deploys
    # only onto an existing object its subject owns. Alice creates the stamp verb's object first.
    curl -gs -o /dev/null -X PUT -H "Authorization: Bearer $DA" -H 'Content-Type: application/json' \
      --data-binary '{"s":"anchor"}' "$DB/act/dgspike"
    G="$(curl -gs -X POST -H "Authorization: Bearer $DA" -H 'Content-Type: application/json' \
      --data-binary '{"actor":"bob"}' "$DB/act/tokens/grants")"
    GID="$(printf '%s' "$G" | d_json "d['id']")"
    # 1. exchange: bob's own bearer is the proof; the token acts as alice.
    X="$(curl -gs -X POST -H 'Content-Type: application/x-www-form-urlencoded' \
      --data-urlencode 'grant_type=urn:ietf:params:oauth:grant-type:token-exchange' \
      --data-urlencode "subject_token=$GID" \
      --data-urlencode 'subject_token_type=urn:restact:params:oauth:token-type:grant' \
      --data-urlencode "actor_token=$DBOB" \
      --data-urlencode 'actor_token_type=urn:ietf:params:oauth:token-type:access_token' \
      "$DB/act/tokens/exchange")"
    DT="$(printf '%s' "$X" | d_json "d['access_token']")"
    if [ -n "$DT" ] && [ "$(printf '%s' "$X" | d_json "d['subject']")" = "alice" ]; then
      ok "exchange: bob's proof yields a token whose subject is alice"
    else
      bad "exchange: no delegated token for the grant (got: $X)"
    fi
    code_dt() { d_status -H "Authorization: Bearer $DT" "$@"; }
    [ "$(code_dt "$DB/act/dgspike/priv")" = 200 ] && ok "exchange: the delegated token reads alice's owner-only object" \
      || bad "exchange: the delegated token could not read alice's owner-only object"
    [ "$(d_status -H "Authorization: Bearer $DBOB" "$DB/act/dgspike/priv")" != 200 ] \
      && ok "exchange: bob's own bearer is refused the same object (the actor adds nothing)" \
      || bad "exchange: bob's own bearer read alice's owner-only object"
    # 2. read-only: the default grant is read-only; a write is delegation-bound.
    W="$(curl -gs -X PUT -H "Authorization: Bearer $DT" -H 'Content-Type: application/json' \
      --data-binary '{"s":"x"}' "$DB/act/dgspike/priv")"
    case "$W" in
      *delegation-bound*) ok "read-only: a delegated write is refused delegation-bound" ;;
      *) bad "read-only: a delegated write was not delegation-bound (got: $W)" ;;
    esac
    # 3. stamp: under a write grant the agent deploys an elevated verb; it is stamped.
    check_code "stamp: PATCH read_only:false" 200 -X PATCH -H "Authorization: Bearer $DA" \
      -H 'Content-Type: application/json' --data-binary '{"read_only":false}' "$DB/act/tokens/grants/$GID"
    check_code "stamp: the delegated token deploys a runs_as=owner action" 201 -X POST \
      -H "Authorization: Bearer $DT" -H 'Content-Type: text/javascript' \
      --data-binary 'function invoke(i){ return "ok"; }' \
      "$DB/act/modules?verb=dgspike:act&kind=action&runs_as=owner&exec=public&lang=text/javascript&$WALL"
    META="$(curl -gs -H "Authorization: Bearer $DA" "$DB/act/dgspike:act/meta")"
    if [ "$(printf '%s' "$META" | d_json "d.get('boundVia')")" = bob ] \
      && [ "$(printf '%s' "$META" | d_json "'boundVia' in d['verb']")" = False ] && ! printf '%s' "$META" | grep -qF "$GID"; then
      ok "stamp: meta shows boundVia = bob at its top level (not in verb) and never a grant id"
    else
      bad "stamp: meta must show boundVia = bob and no grant id (got: $META)"
    fi
    check_code "stamp: bob's own invocation runs while the grant is live" 200 -X POST \
      -H "Authorization: Bearer $DBOB" --data-binary x "$DB/act/dgspike:act"
    # 4. revocation: the next request after DELETE is 401; the stamped verb pauses.
    check_code "revocation: alice deletes the grant" 204 -X DELETE -H "Authorization: Bearer $DA" "$DB/act/tokens/grants/$GID"
    [ "$(code_dt "$DB/act/dgspike/priv")" = 401 ] && ok "revocation: the delegated token is 401 on its next request" \
      || bad "revocation: the delegated token still works after DELETE"
    P="$(curl -gs -X POST -H "Authorization: Bearer $DBOB" --data-binary x "$DB/act/dgspike:act")"
    case "$P" in
      *delegation-bound*) ok "stamp: the stamped verb pauses once the grant is gone (delegation-bound)" ;;
      *) bad "stamp: the stamped verb still runs after revocation (got: $P)" ;;
    esac
  fi
  kill "$DHOST" 2>/dev/null; wait "$DHOST" 2>/dev/null; DHOST=
fi
# ---- END delegated tokens ---------------------------------------------------------------

# ---- HTTP-shaped verbs (ADR-0161, feature verb-http-handler) ------------------------------------------
# A second host with the switch on, so the section runs whether or not the default host offers the token.
# The refusals are the point: a verb that sets a status, header or Location the draft refuses is answered 500
# invalid-verb-response, and a status of 400 or more leaves no write behind.
say "HTTP-shaped verbs (ADR-0161)"
HPROBE=examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm
if [ ! -f "$HPROBE" ]; then
  bad "the http-probe fixture is missing ($HPROBE)"
else
  # While the default host does not offer the token, it refuses every parameter the token covers.
  case "$(curl -gs "$B/.well-known/restact")" in
    *'"verb-http-handler"'*) echo "  (the default host offers verb-http-handler; the absent-token refusal is covered by the conformance suite)" ;;
    *)
      A="$(curl -gs -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=httpabs:fn&kind=function&http=true")"
      case "$A" in *"'http'"*invalid-input*|*invalid-input*"'http'"*) ok "http-verbs: with the token not offered, ?http=true is refused 400 naming http" ;; *) bad "http-verbs: ?http=true was not refused as an unrecognized parameter (got: $A)" ;; esac
      check_code "http-verbs: with the token not offered, a component importing request/response is refused at upload" 403 -X POST -H 'Content-Type: application/wasm' --data-binary @"$HPROBE" "$B/act/modules?verb=httpabs:probe&kind=function"
      ;;
  esac
  HLOG="$RUN_DIR/http.log"
  secondary_env http
  env ${SECONDARY_ENV[@]+"${SECONDARY_ENV[@]}"} RESTACT_BIND="127.0.0.1:$HPORT" RESTACT_VERB_HTTP_HANDLERS=1 ./target/debug/restactd >"$HLOG" 2>&1 &
  HHOST=$!
  HB="localhost:$HPORT"
  for _ in $(seq 1 3000); do curl -sf "$HB/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  if ! curl -sf "$HB/healthz" >/dev/null 2>&1; then
    bad "http-verbs: the host with RESTACT_VERB_HTTP_HANDLERS=1 did not start on :$HPORT (log: $HLOG)"
  else
    check_json "http-verbs: discovery advertises verb-http-handler and lists the request-header ceiling" \
      "'verb-http-handler' in d['service']['features'] and isinstance(d['service']['httpVerbs']['requestHeaders'], list)" "$HB/.well-known/restact"
    HM='Content-Type: application/wasm'
    HJ='Content-Type: application/json'
    # No `http` declaration: the component is refused, naming the parameter.
    HNO="$(curl -gs -X POST -H "$HM" --data-binary @"$HPROBE" "$HB/act/modules?verb=httpsmk-no:act&kind=action")"
    case "$HNO" in *invalid-input*"http"*|*"http"*invalid-input*) ok "http-verbs: a component importing request/response without http=true is refused 400 naming http" ;; *) bad "http-verbs: no http=true was not refused (got: $HNO)" ;; esac
    check_code "http-verbs: request_headers without http=true -> 400" 400 -X POST -H "$HM" --data-binary @"$HPROBE" "$HB/act/modules?verb=httpsmk-no:act&kind=action&request_headers=accept"
    check_code "http-verbs: deploy the probe as an HTTP action -> 201" 201 -X POST -H "$HM" --data-binary @"$HPROBE" "$HB/act/modules?verb=httpsmk:act&kind=action&http=true"
    check_code "http-verbs: deploy the probe as an HTTP function -> 201" 201 -X POST -H "$HM" --data-binary @"$HPROBE" "$HB/act/modules?verb=httpsmk:fn&kind=function&http=true"
    check_code "http-verbs: deploy the probe with a same-origin redirect grant -> 201" 201 -X POST -H "$HM" --data-binary @"$HPROBE" "$HB/act/modules?verb=httpsmk-red:act&kind=action&http=true&redirects=same-origin"
    # Happy path: the verb's status, Location and body are the response.
    HC='[{"op":"set-status","value":201},{"op":"set-header","name":"Location","value":"/httpsmk/1"},{"op":"body","value":"made"}]'
    check_code "http-verbs: an action answers the status it set (201)" 201 -X POST -H "$HJ" --data-binary "$HC" "$HB/act/httpsmk:act"
    check_body "http-verbs: the verb's body is the response body" "made" -X POST -H "$HJ" --data-binary "$HC" "$HB/act/httpsmk:act"
    check_header "http-verbs: the Location the verb set is sent" "ocation: /httpsmk/1" -X POST -H "$HJ" --data-binary "$HC" "$HB/act/httpsmk:act"
    check_code "http-verbs: an action answers 204 with no body" 204 -X POST -H "$HJ" --data-binary '[{"op":"set-status","value":204}]' "$HB/act/httpsmk:act"
    check_code "http-verbs: an action answers 409 as the verb set it" 409 -X POST -H "$HJ" --data-binary '[{"op":"set-status","value":409},{"op":"body","value":"taken"}]' "$HB/act/httpsmk:act"
    check_body "http-verbs: the 409's body is the verb's own" "taken" -X POST -H "$HJ" --data-binary '[{"op":"set-status","value":409},{"op":"body","value":"taken"}]' "$HB/act/httpsmk:act"
    check_code "http-verbs: a function answers 404 as the verb set it (ops as ?input=)" 404 -G --data-urlencode 'input=[{"op":"set-status","value":404}]' "$HB/act/httpsmk:fn"
    check_code "http-verbs: a function with no status set answers 200" 200 -G --data-urlencode 'input=[{"op":"body","value":"ok"}]' "$HB/act/httpsmk:fn"
    check_header "http-verbs: a function's 200 carries an entity tag" "tag:" -G --data-urlencode 'input=[{"op":"body","value":"ok"}]' "$HB/act/httpsmk:fn"
    check_header "http-verbs: a function's response is no-cache" "no-cache" -G --data-urlencode 'input=[{"op":"body","value":"ok"}]' "$HB/act/httpsmk:fn"
    check_header "http-verbs: an action's response is no-store" "no-store" -X POST -H "$HJ" --data-binary '[{"op":"body","value":"ok"}]' "$HB/act/httpsmk:act"
    check_body "http-verbs: the request method reaches the verb" "POST" -X POST -H "$HJ" --data-binary '[{"op":"method"}]' "$HB/act/httpsmk:act"
    # Refusals: what a verb may not set, with the writes it made.
    for _S in 101 401 429 500 304 301 307 308 206 302; do
      check_body "http-verbs: an action that sets status $_S is answered 500 invalid-verb-response" "invalid-verb-response" -X POST -H "$HJ" --data-binary "[{\"op\":\"set-status\",\"value\":$_S}]" "$HB/act/httpsmk:act"
    done
    check_code "http-verbs: a refused status is a 500" 500 -X POST -H "$HJ" --data-binary '[{"op":"set-status","value":401}]' "$HB/act/httpsmk:act"
    check_body "http-verbs: a function that sets 303 is refused" "invalid-verb-response" -G --data-urlencode 'input=[{"op":"set-status","value":303}]' "$HB/act/httpsmk:fn"
    check_body "http-verbs: a 204 with a body is refused" "invalid-verb-response" -X POST -H "$HJ" --data-binary '[{"op":"set-status","value":204},{"op":"body","value":"x"}]' "$HB/act/httpsmk:act"
    check_body "http-verbs: a refused status is sticky, whatever the verb then sets" "invalid-verb-response" -X POST -H "$HJ" --data-binary '[{"op":"set-status","value":101},{"op":"set-status","value":200}]' "$HB/act/httpsmk:act"
    for _H in Set-Cookie Content-Length Access-Control-Allow-Origin Strict-Transport-Security Refresh WWW-Authenticate ETag X-Accel-Redirect; do
      check_body "http-verbs: a verb may not set $_H" "invalid-verb-response" -X POST -H "$HJ" --data-binary "[{\"op\":\"set-header\",\"name\":\"$_H\",\"value\":\"zz-9\"}]" "$HB/act/httpsmk:act"
    done
    check_nbody "http-verbs: a refused header's value is not repeated in the refusal" "zz-9" -X POST -H "$HJ" --data-binary '[{"op":"set-header","name":"Set-Cookie","value":"zz-9"}]' "$HB/act/httpsmk:act"
    check_nbody "http-verbs: a header injected through a value never reaches the response" "injected=1" -D - -o /dev/null -X POST -H "$HJ" --data-binary '[{"op":"set-header","name":"Content-Language","value":"en\r\nSet-Cookie: injected=1"}]' "$HB/act/httpsmk:act"
    check_body "http-verbs: a function's Cache-Control may only add no-store or must-revalidate" "invalid-verb-response" -G --data-urlencode 'input=[{"op":"set-header","name":"Cache-Control","value":"public, max-age=60"}]' "$HB/act/httpsmk:fn"
    # Location: the vectors that redirect to another origin are refused, on a grant that admits redirects.
    for _L in '//evil.example/' '/\\evil.example/' '/%5Cevil.example/' '/%2F%2Fevil.example/' '/.//evil.example/' 'https:evil.example' 'javascript:alert(1)' 'https://partner.example/cb'; do
      _LJ="$(python3 -c 'import json,sys; print(json.dumps([{"op":"set-status","value":303},{"op":"set-header","name":"Location","value":sys.argv[1]}]))' "$_L" 2>/dev/null)"
      [ -n "$_LJ" ] && check_body "http-verbs: a Location of $_L is refused" "invalid-verb-response" -X POST -H "$HJ" --data-binary "$_LJ" "$HB/act/httpsmk-red:act"
    done
    check_code "http-verbs: a same-origin Location with a 303 is served" 303 -X POST -H "$HJ" --data-binary '[{"op":"set-status","value":303},{"op":"set-header","name":"Location","value":"/a/b"}]' "$HB/act/httpsmk-red:act"
    check_code "http-verbs: a 303 under the default grant (none) is refused" 500 -X POST -H "$HJ" --data-binary '[{"op":"set-status","value":303},{"op":"set-header","name":"Location","value":"/a/b"}]' "$HB/act/httpsmk:act"
    # Commit predicate: a status below 400 commits the verb's write, a status of 400 or more discards it.
    check_code "http-verbs: deploy the commit probe -> 201" 201 -X POST -H "$HM" --data-binary @"$HPROBE" "$HB/act/modules?verb=httpsmk-cm:act&kind=action&http=true"
    check_code "http-verbs: an action that writes and answers 201" 201 -X POST -H "$HJ" --data-binary '[{"op":"set","value":"committed-9"},{"op":"set-status","value":201}]' "$HB/act/httpsmk-cm:act"
    check_body "http-verbs: a status below 400 commits the write" "committed-9" "$HB/act/httpsmk-cm"
    check_code "http-verbs: deploy the discard probe -> 201" 201 -X POST -H "$HM" --data-binary @"$HPROBE" "$HB/act/modules?verb=httpsmk-dc:act&kind=action&http=true"
    check_code "http-verbs: an action that writes and answers 409" 409 -X POST -H "$HJ" --data-binary '[{"op":"set","value":"discarded-9"},{"op":"set-status","value":409}]' "$HB/act/httpsmk-dc:act"
    check_nbody "http-verbs: a status of 400 or more discards the write" "discarded-9" "$HB/act/httpsmk-dc"
    check_code "http-verbs: an undeclared request header is an error to the verb, not none" 200 -X POST -H "$HJ" --data-binary '[{"op":"header","name":"x-undeclared"}]' "$HB/act/httpsmk:act"
    check_body "http-verbs: ... and it names request_headers" "request_headers" -X POST -H "$HJ" --data-binary '[{"op":"header","name":"x-undeclared"}]' "$HB/act/httpsmk:act"
    check_code "http-verbs: a request header on the fixed deny cannot be declared" 400 -X POST -H "$HM" --data-binary @"$HPROBE" "$HB/act/modules?verb=httpsmk-deny:fn&kind=function&http=true&request_headers=authorization"
    check_code "http-verbs: an HTTP verb may not declare a call to an action" 400 -X POST -H "$HM" --data-binary @"$HPROBE" "$HB/act/modules?verb=httpsmk-call:fn&kind=function&http=true&calls=httpsmk:act"
  fi
  [ -n "${HHOST:-}" ] && { kill "$HHOST" 2>/dev/null; wait "$HHOST" 2>/dev/null; HHOST=; }
fi
# ---- END HTTP-shaped verbs ----------------------------------------------------------------------------

# ---- Events: a verb publishes only on topics it has authority over, and every frame says who published it ----
say "Events: publisher stamp and reserved names (restact#311)"
if [ -f "$RUNNER" ]; then
  EVPUB='function invoke(i){ var a = JSON.parse(i); publish("evsmk/t", a.n, a.d); return "ok"; }'
  check_code "deploy evsmk:pub (js action) -> 201" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$EVPUB" "$B/act/modules?verb=evsmk:pub&event=allow&kind=action&lang=text/javascript&$WALL"
  check_code "create the topic object -> 201" 201 -X PUT -H 'Content-Type: application/json' -d '{"k":"v"}' "$B/act/evsmk/t"
  check_code "a verb publishing ping -> 200" 200 -X POST -d '{"n":"ping","d":"{}"}' "$B/act/evsmk:pub"
  check_code "a verb publishing a forged onDelete is refused -> 403" 403 -X POST -d '{"n":"onDelete","d":"{}"}' "$B/act/evsmk:pub"
  check_code "a verb publishing a name with a newline is refused -> 422" 422 -X POST -d '{"n":"a\nb","d":"{}"}' "$B/act/evsmk:pub"
  check_code "a verb publishing a non-object payload is refused -> 422" 422 -X POST -d '{"n":"ping","d":"[]"}' "$B/act/evsmk:pub"
  EVS="$(curl -gsN -m 3 -H 'Accept: text/event-stream' "$B/act/evsmk/t" 2>/dev/null || true)"
  case "$EVS" in *"event: ping"*) ok "events: the ping frame is on the stream (the stream is live)";; *) bad "events: no ping frame (got: $EVS)";; esac
  case "$EVS" in *'"$publisher":{"kind":"verb","verb":"evsmk:pub"}'*) ok "events: a verb's frame carries its route pattern";; *) bad "events: no verb stamp (got: $EVS)";; esac
  case "$EVS" in *'event: onCreate'*'"$publisher":{"kind":"host"}'*) ok "events: the PUT's onCreate frame carries the host stamp";; *) bad "events: no host stamp on onCreate (got: $EVS)";; esac
  case "$EVS" in *"event: onDelete"*) bad "events: a forged onDelete reached the stream";; *) ok "events: the forged onDelete never reached the stream";; esac
else
  skip_or_fail "events publisher stamp — JS runner unavailable (run scripts/build-js-runner.sh)"
fi


# ---- A call edge's kind is recorded when its caller is written (ADR-0043) ----
say "Calls: a stale function edge is refused until the caller is written again; the list splits before it decodes"
if [ -f "$RUNNER" ]; then
  EKJS='Content-Type: text/javascript'
  EKM="$B/act/modules"
  EK_TFN='function invoke(i){ return "t-fn-ran"; }'
  EK_TACT='function invoke(i){ obj.set("ran", "marker-yes"); return "t-act-ran"; }'
  EK_CALLER='function invoke(i){ return compose("ekt:run", "{}"); }'
  EKQ='lang=text/javascript&exec=public'
  check_code "calls: deploy ekt:run as a function -> 201" 201 -X POST -H "$EKJS" --data-binary "$EK_TFN" "$EKM?verb=ekt:run&kind=function&$EKQ&$WALL"
  check_code "calls: deploy eka:run as an action calling it -> 201" 201 -X POST -H "$EKJS" --data-binary "$EK_CALLER" "$EKM?verb=eka:run&kind=action&calls=ekt:run&$EKQ&$WALL"
  check_body "calls: control, the call runs while the target is a function" "t-fn-ran" -X POST -d '{}' "$B/act/eka:run"
  check_code "calls: redeploy ekt:run as an action -> 201" 201 -X POST -H "$EKJS" --data-binary "$EK_TACT" "$EKM?verb=ekt:run&kind=action&$EKQ&$WALL"
  check_code "calls: the stale function edge is refused -> 403" 403 -X POST -d '{}' "$B/act/eka:run"
  check_body "calls: ... as forbidden-side-effect" "forbidden-side-effect" -X POST -d '{}' "$B/act/eka:run"
  check_nbody "calls: ... and the target did not run" "t-act-ran" -X POST -d '{}' "$B/act/eka:run"
  check_nbody "calls: ... nor wrote its object" "marker-yes" "$B/act/ekt"
  check_json "calls: discovery keeps the recorded kind across the flip" \
    "any(e['route'] == 'eka:run' and e['verb']['callGraph'] == [{'verb': 'ekt:run', 'kind': 'function'}] for e in d['verbs'])" \
    "$B/.well-known/restact"
  check_code_any "calls: a policy write on the caller is accepted" "200|204" -X PUT -H "$JA" -d '{"execute":["public"]}' "$B/act/eka:run/policy"
  check_code "calls: ... still refused after the policy write" 403 -X POST -d '{}' "$B/act/eka:run"
  check_code "calls: deploy eka:run again -> 201" 201 -X POST -H "$EKJS" --data-binary "$EK_CALLER" "$EKM?verb=eka:run&kind=action&calls=ekt:run&$EKQ&$WALL"
  check_body "calls: the redeployed caller reaches the action" "t-act-ran" -X POST -d '{}' "$B/act/eka:run"
  check_json "calls: discovery now records the edge as an action" \
    "any(e['route'] == 'eka:run' and e['verb']['callGraph'] == [{'verb': 'ekt:run', 'kind': 'action'}] for e in d['verbs'])" \
    "$B/.well-known/restact"
  # The list is split on a literal comma before an entry is decoded: %2C stays inside its entry.
  check_code "calls: calls=ek%2Cx:go,ekt:run -> 201" 201 -X POST -H "$EKJS" --data-binary "$EK_CALLER" "$EKM?verb=ekc:run&kind=action&calls=ek%2Cx:go,ekt:run&$EKQ&$WALL"
  check_json "calls: ... declares two edges, one holding a comma" \
    "any(e['route'] == 'ekc:run' and sorted(c['verb'] for c in e['verb']['callGraph']) == ['ek,x:go', 'ekt:run'] for e in d['verbs'])" \
    "$B/.well-known/restact"
  check_code "calls: an entry that is not UTF-8 -> 400" 400 -X POST -H "$EKJS" --data-binary "$EK_CALLER" "$EKM?verb=ekb:run&kind=action&calls=ekt:run,%FF&$EKQ&$WALL"
else
  skip_or_fail "calls edge kinds — JS runner unavailable (run scripts/build-js-runner.sh)"
fi


echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
