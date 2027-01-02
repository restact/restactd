#!/usr/bin/env bash
# Phase 5 — run the black-box conformance suite against the reference host.
#
# Builds the host + the conformance runner + the fixture components, starts the
# host, and runs `restact-conformance`, which reads the discovery document and
# asserts the mandatory core plus each advertised optional feature. The runner
# exits non-zero on any failure.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
LEGS="$(printf '%s' "${RESTACT_CONFORMANCE_LEGS:-all}" | tr -d '[:space:]')"
leg() { case ",$LEGS," in *,all,*|*",$1,"*) return 0 ;; *) return 1 ;; esac; }
[ -n "$(printf '%s' "$LEGS" | tr -d ',')" ] || { echo "RESTACT_CONFORMANCE_LEGS names no leg (want inproc, iso, objbind, strict, webhook, httpoff, identreal, postgres or all)"; exit 2; }
for l in $(echo "$LEGS" | tr ',' ' '); do
  case "$l" in all|inproc|iso|objbind|strict|webhook|httpoff|identreal|postgres) ;; *) echo "RESTACT_CONFORMANCE_LEGS: unknown leg '$l' (want inproc, iso, objbind, strict, webhook, httpoff, identreal, postgres or all)"; exit 2 ;; esac
done
# The PostgreSQL leg runs only when it is named: `all` leaves it out, since it needs a server. RESTACT_DATABASE_URL is an
# admin URL on it, and is taken out of the environment so that no other leg's host opens a database.
PG_ADMIN_URL="${RESTACT_DATABASE_URL:-}"; PG_PREFIX=conf; unset RESTACT_DATABASE_URL
. ./scripts/lib/pg-db.sh
PG_LEG=; HOST_FEATURES=()
case ",$LEGS," in *,postgres,*)
  [ -n "$PG_ADMIN_URL" ] || { echo "the postgres leg needs RESTACT_DATABASE_URL (an admin URL on a PostgreSQL server)"; exit 2; }
  command -v psql >/dev/null 2>&1 || command -v docker >/dev/null 2>&1 || { echo "the postgres leg needs psql or docker"; exit 2; }
  PG_LEG=1; HOST_FEATURES=(--features restactd/postgres) ;;
esac
[ -z "$PG_ADMIN_URL" ] || [ -n "$PG_LEG" ] || echo "NOTE: RESTACT_DATABASE_URL is set, but the postgres leg runs only when RESTACT_CONFORMANCE_LEGS names it"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
WC=examples/word-count/target/wasm32-wasip1/release/word_count.wasm
NET=examples/netizen/target/wasm32-wasip2/release/netizen.wasm
HTTP=examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm  # the HTTP-verb fixture (verb-http-handler)
HTTP_QUERY=examples/http-probe-query/target/wasm32-wasip1/release/http_probe_query.wasm  # the HTTP-verb fixture that also reads query parameters (verb-http-query)
OBJPROBE=examples/obj-probe-wscope-sdk/target/wasm32-wasip2/release/obj_probe_wscope_sdk.wasm  # the write-scope checks' stranger's action (invocation-write-scope)
OBJPROBE_EVENT=examples/obj-probe-sdk/target/wasm32-wasip2/release/obj_probe_sdk.wasm  # the publish check's probe (imports event)
BYTES=examples/bytes-sdk/target/wasm32-wasip2/release/bytes_sdk.wasm
COUNTER=examples/playground/examples/counter.js  # JavaScript counter fixture (source) for data-properties
LOG="$(mktemp "${TMPDIR:-/tmp}/restact-conformance.XXXXXX")"
# The port the host under test binds (loopback). Default 8080 keeps CI unchanged; on a shared
# box where 8080 belongs to something else, set RESTACT_TEST_PORT (alias RESTACT_CONFORMANCE_PORT) to a free port.
RESTACT_TEST_PORT="${RESTACT_CONFORMANCE_PORT:-${RESTACT_TEST_PORT:-8080}}"   # RESTACT_CONFORMANCE_PORT: alias, wins here
. ./scripts/lib/test-host.sh   # cwd is the repo root here (cd above)
# A debug host can need more than the default 30 s of CPU to compile the Python runner into an empty cache, and then drops the tier.
export RESTACT_COMPILE_CPU_SECONDS="${RESTACT_COMPILE_CPU_SECONDS:-300}"
# The discovery-walking checks (CORE/DISC-03/04, OPT/OPENAPI-01) iterate the seeded verbs and pass vacuously on an empty host.
test_host_seed_default   # a caller-set RESTACT_SEED_DIRS, even empty, wins
test_host_preflight
PORT="$RESTACT_TEST_PORT"
HOST=
SECRET="conf-secret-$$-padding-to-32-bytes"

cleanup() { [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; pg_drop_db; if [ "${RC:-0}" -eq 0 ]; then rm -f "$LOG"; fi; }
trap cleanup EXIT

# Mint HS256 test tokens (so the suite can exercise authorization). If openssl
# is unavailable, the AUTHZ checks SKIP.
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() {
  local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}
# Like mint, with an extra-claims JSON fragment (e.g. a `groups` claim for the
# identity.groups() / caller-groups check).
mint_with() {
  local sub="$1" extra="$2" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp,$extra}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}
ALICE=""; BOB=""; GINA=""; CLIENT=""; OPERATOR=""; DELEG_REG=""; DELEG_DOOR=""; DELEG_AUD=""
if command -v openssl >/dev/null 2>&1; then
  # Both carry identity:disclose: a server that requires the caller's consent before a verb stores their real subject
  # (OBJ/SET-SUBJECT) gets it; one that does not require it ignores the scope. No check reads or matches scopes.
  ALICE="$(mint_with alice '"scope":"identity:disclose"')"; BOB="$(mint_with bob '"scope":"identity:disclose"')"
  GINA="$(mint_with gina '"groups":["builders"]')"
  # An ordinary bearer whose subject begins `client:` (ADR-0109 D8's reservation: AUTHZ/DELEG-CLIENT-SUBJECT).
  CLIENT="$(mint client:conformance)"
  # restact#254 (ADR-0111 D3/D9): the operator named by RESTACT_ADMIN_REOWN below; RESTACT_ADMIN_RESET
  # names the same subject, so it may deploy the service-root fixture (restact#469).
  OPERATOR="$(mint conf-operator)"
  # restact#368: owners of their own for the two long delegation cases, so their grant writes
  # land in a fresh per-subject rate bucket (ADR-0109 D2) instead of sleeping out alice's.
  DELEG_REG="$(mint conf-deleg-reg)"; DELEG_DOOR="$(mint conf-deleg-door)"
  # #1092: alice with the reserved `restact-delegated` aud; a host without delegated-tokens must 401 it (CORE/RESERVED-DELEG-AUD-01).
  DELEG_AUD="$(mint_with alice '"aud":["restact-delegated"]')"
fi
# M3: a host with auth configured refuses ANONYMOUS mutations (so an unauthenticated
# attacker can't seize anonymously-owned resources). So enable host auth ONLY when we
# have tokens, and authenticate the default conformance client (the one that deploys
# fixtures + drives most checks) as alice. With no openssl (no tokens) the host runs
# WITHOUT auth (anonymous-open) and the anonymous client can still deploy.
if [ -n "$ALICE" ]; then JWT_SECRET_VAL="$SECRET"; else JWT_SECRET_VAL=""; fi

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

say "Build host, conformance runner, and fixtures"
cargo build -p restactd -p restact-conformance ${HOST_FEATURES[@]+"${HOST_FEATURES[@]}"} >/dev/null 2>&1 || { echo "native build failed"; exit 2; }
build_guest component demo || { echo "demo build failed"; exit 2; }
build_guest component word-count || { echo "word-count build failed"; exit 2; }
build_guest component netizen --target wasm32-wasip2 || { echo "netizen build failed"; exit 2; }
build_guest component http-probe || { echo "http-probe build failed"; exit 2; }
build_guest component http-probe-query || { echo "http-probe-query build failed"; exit 2; }
build_guest sdk obj-probe-wscope-sdk || { echo "obj-probe-wscope-sdk build failed"; exit 2; }
build_guest sdk obj-probe-sdk || { echo "obj-probe-sdk build failed"; exit 2; }
build_guest sdk bytes-sdk || { echo "bytes-sdk build failed"; exit 2; }
# The data-properties checks deploy a JavaScript counter fixture (source), which
# needs the shared JS runtime registered on the host. Build the runner (the host
# bootstraps it from the default path); if it can't be built, those checks SKIP.
RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
guests_prebuilt && { require_guest "$RUNNER" || exit 2; }
[ -f "$RUNNER" ] || ./scripts/build-js-runner.sh >/dev/null 2>&1 || true
{ [ -f "$RUNNER" ] && [ -f "$COUNTER" ]; } && FIX_COUNTER="$COUNTER" || FIX_COUNTER=""
# RESTACT_REQUIRE_JS=1 (CI) refuses to "pass with skips" when the untrusted-JS TCB
# isn't testable: without the runner the source-languages feature isn't advertised
# and every JS-tier check silently skips. Fail loudly instead.
if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ] && [ -z "$FIX_COUNTER" ]; then
  echo "RESTACT_REQUIRE_JS=1 but the JS runner/counter fixture is unavailable"; exit 2
fi
# The Python (monty) runtime (ADR-0025): build it so the host registers the
# text/x-python tier and the PY-* conformance checks run; absent → they SKIP.
PYRUNNER=examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
guests_prebuilt && { require_guest "$PYRUNNER" || exit 2; }
[ -f "$PYRUNNER" ] || ./scripts/build-py-runner.sh >/dev/null 2>&1 || true
if [ "${RESTACT_REQUIRE_PY:-0}" = 1 ] && [ ! -f "$PYRUNNER" ]; then
  echo "RESTACT_REQUIRE_PY=1 but the Python runner is unavailable"; exit 2
fi

# Whether the host under test has HTTP verbs on (the default): the suite then requires the token, so its checks
# cannot pass by skipping. The `httpoff` leg covers a host with the switch off.
http_verbs_on() { case "${RESTACT_VERB_HTTP_HANDLERS:-1}" in 1|on|true|yes|On|ON|True|TRUE|Yes|YES) return 0 ;; *) return 1 ;; esac; }
# The tokens the legs that boot the full HTTP-verb surface require; a leg that boots no MCP facet (core-minimal,
# object binding) clears it with `HV_REQ=`.
HV_DEFAULT=; http_verbs_on && HV_DEFAULT=verb-http-handler,mcp-facet
# The MCP facet rides along with the switch, so the facet's HTTP-verb checks run rather than skip (ADR-0161 D15).
MCP_ON=; http_verbs_on && MCP_ON=RESTACT_MCP=1

# Every host this script starts allows this origin, so CORE/CORS-01 runs on each backend instead of skipping.
CORS_ORIGIN=http://conformance.example
export RESTACT_CORS_ALLOW_ORIGIN="$CORS_ORIGIN"

# One conformance run against the host `run_against` started: every fixture and token the suite
# takes, plus any arguments (e.g. `--profile core`).
conf() {
  RESTACT_CONFORMANCE_CORS_ORIGIN="$CORS_ORIGIN" RESTACT_FIX_DEMO="$DEMO" RESTACT_FIX_WC="$WC" RESTACT_FIX_NET="$NET" \
    RESTACT_FIX_HTTP="$HTTP" RESTACT_FIX_HTTP_QUERY="$HTTP_QUERY" RESTACT_FIX_COUNTER="$FIX_COUNTER" RESTACT_FIX_OBJPROBE="$OBJPROBE" RESTACT_FIX_OBJPROBE_EVENT="$OBJPROBE_EVENT" RESTACT_FIX_BYTES="$BYTES" \
    RESTACT_TOKEN_ALICE="$ALICE" RESTACT_TOKEN_BOB="$BOB" \
    RESTACT_TOKEN_GROUPS="$GINA" RESTACT_TOKEN_CLIENT="$CLIENT" \
    RESTACT_CONFORMANCE_REQUIRE_FEATURES="atomic-conditional,composition-limits,verb-schemas,verb-owned-by-caller,object-data-read,invocation-write-scope,${ALICE:+invocation-compute-units,}event-publish-policy,ephemeral-events,verb-conditional-deployment,$([ -n "$ALICE" ] && [ "${RESTACT_REQUIRE_JS:-0}" = 1 ] && echo 'delegated-tokens,delegated-client-actors,identity-actor,object-provenance,identity-subject-kind,object-set-subject'),$([ -n "$ALICE" ] && [ "${RESTACT_REQUIRE_JS:-0}" = 1 ] && [ -n "${HV_REQ-$HV_DEFAULT}" ] && echo mcp-delegated-tokens),${HV_REQ-$HV_DEFAULT},${CONF_REQUIRE:-}" \
    RESTACT_TOKEN_OPERATOR="$OPERATOR" RESTACT_TOKEN_DELEGATED_AUD="$DELEG_AUD" \
    RESTACT_TOKEN_DELEG_REG="$DELEG_REG" RESTACT_TOKEN_DELEG_DOOR="$DELEG_DOOR" \
    RESTACT_CONFORMANCE_TOKEN="$ALICE" \
    RESTACT_BASE_URL="http://127.0.0.1:$PORT" \
    ./target/debug/restact-conformance "$@" || { RC=1; return 1; }
}

# `--profile core` must run only core checks, and say which it ran. The printed label is
# `<document> §<section>`, so a core run has `core §` on every result line and no extension's
# checks (events, delegation, objects, connectors, presentation, http-verbs, mcp) anywhere in the list.
assert_core_profile() {
  local out n bad
  out="$(mktemp "${TMPDIR:-/tmp}/restact-conf-profile.XXXXXX")"
  conf --profile core >"$out" 2>&1 || { echo "FAIL ($1): --profile core exited non-zero"; cat "$out"; }
  sed -i.bak 's/\x1b\[[0-9;]*m//g' "$out"; rm -f "$out.bak"   # -i.bak: BSD sed (macOS) reads a bare -i's next word as the suffix
  n="$(grep -cE '^ +(PASS|FAIL|SKIP|WARN) ' "$out")"
  bad="$(grep -E '^ +(PASS|FAIL|SKIP|WARN) ' "$out" | grep -v ' core §' || true)"
  if [ "$n" -lt 10 ]; then echo "FAIL ($1): --profile core listed only $n checks (want the core's own, at least 10)"; RC=1; fi
  if [ -n "$bad" ]; then echo "FAIL ($1): --profile core ran checks not defined by the core:"; echo "$bad"; RC=1; fi
  grep -qE '^ +(PASS|FAIL|SKIP|WARN) CORE/DISC-01 ' "$out" || { echo "FAIL ($1): --profile core did not list CORE/DISC-01"; RC=1; }
  # Membership is decided by the printed label alone: no result line may carry an extension's
  # label (the id prefix says nothing, e.g. OPT/EVENT-RESERVED-NAMES is a core rule).
  if grep -E '^ +(PASS|FAIL|SKIP|WARN) ' "$out" | grep -qE ' (objects|events|delegation|connectors|presentation|http-verbs|mcp|restactd) §'; then
    echo "FAIL ($1): --profile core listed a check labelled with an extension document"; RC=1
  fi
  for ext in AUTHZ/DELEG- OPT/ADMIN-REOWN OPT/OBJLIST OPT/OBJBIND; do
    if grep -qE "^ +(PASS|FAIL|SKIP|WARN) $ext" "$out"; then echo "FAIL ($1): --profile core listed an extension check ($ext*)"; RC=1; fi
  done
  rm -f "$out"
}

# An unknown profile is a usage error (exit 2) that names the value, before any host is contacted.
bogus="$(./target/debug/restact-conformance --profile bogus-profile 2>&1 >/dev/null)"; brc=$?
if [ "$brc" -ne 2 ] || ! printf '%s' "$bogus" | grep -q 'bogus-profile'; then
  echo "FAIL: --profile bogus-profile must exit 2 naming the value (exit $brc): $bogus"; exit 1
fi

# Run the SAME suite against each Executor backend to prove identical observable
# behavior (the conformance README's goal).
RC=0
# Start the host `"$@"` on $PORT and wait for /healthz (sets HOST); stop_host kills only that pid.
start_host() {
  local label="$1"; shift
  # A host already answering on this port is not ours: refuse rather than taint the run's
  # assertions, and NEVER kill it (this script only ever kills the PID it started itself;
  # a by-name kill would take down every other restact host on the machine).
  if curl -sf "localhost:$PORT/healthz" >/dev/null 2>&1; then
    echo "something already answers on localhost:$PORT; stop it or set RESTACT_TEST_PORT"; exit 2
  fi
  RESTACT_BIND="127.0.0.1:$PORT" "$@" >"$LOG" 2>&1 &
  HOST=$!
  # Generous window for a cold CI runner: the host AOT-compiles the JS runner + the larger (~3.5 MB)
  # monty Python runner, then seeds the example verbs and the docs renderer (RESTACT_SEED_DIRS, set by
  # test_host_seed_default) before binding; minutes cold on a debug host. Breaks early when ready.
  for _ in $(seq 1 3000); do
    curl -sf localhost:$PORT/healthz >/dev/null 2>&1 && break
    kill -0 "$HOST" 2>/dev/null || { echo "host ($label) exited before it was ready; log follows:"; cat "$LOG" 2>/dev/null; exit 2; }
    sleep 0.1
  done
  if ! curl -sf localhost:$PORT/healthz >/dev/null 2>&1; then
    echo "host ($label) did not start within 300s; log follows:"; cat "$LOG" 2>/dev/null
    kill "$HOST" 2>/dev/null; exit 2
  fi
}
stop_host() { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=; }

# The ids that passed in a run's colourless output, sorted.
passed_ids() { sed -nE 's/^ +PASS ([^ ]+).*/\1/p' "$1" | sort; }

run_against() {
  local label="$1"; shift
  say "Backend: $label"
  start_host "$label" "$@"
  if [ -z "${RESTACT_CONFORMANCE_ONLY:-}" ] && { [ -n "$FIX_COUNTER" ] || [ -f "$PYRUNNER" ]; }; then
    local out; out="$(mktemp "${TMPDIR:-/tmp}/restact-conf-full.XXXXXX")"
    conf >"$out" 2>&1
    sed -i.bak 's/\x1b\[[0-9;]*m//g' "$out"; rm -f "$out.bak"
    cat "$out"
    # restactd refuses a repeated single-value field; the check also accepts a combined read, so only this pins the host's 400.
    if [ -n "$FIX_COUNTER" ] && http_verbs_on && ! grep -qE '^ +PASS OPT/HTTPV-REQUEST-ACCESS .*refused 400 invalid-input' "$out"; then
      echo "FAIL ($label): OPT/HTTPV-REQUEST-ACCESS must PASS refused 400 (a SKIP means verb-http-handler is not advertised; a combined read means the host stopped refusing a repeated field)"; RC=1
    fi
    # Rides along with verb-http-handler.
    if [ -n "$FIX_COUNTER" ] && http_verbs_on && ! grep -qE '^ +PASS OPT/HTTPV-LOCATION-RELATIVE ' "$out"; then
      echo "FAIL ($label): OPT/HTTPV-LOCATION-RELATIVE must PASS (a SKIP means verb-relative-location is not advertised)"; RC=1
    fi
    # Every verb reads the API root, HTTP verbs on or off. The check deploys a JS verb (FIX_COUNTER is empty without the runner).
    if [ -n "$FIX_COUNTER" ] && ! grep -qE '^ +PASS OPT/HOST-API-ROOT ' "$out"; then
      echo "FAIL ($label): OPT/HOST-API-ROOT must PASS (a SKIP means host-api-root is not advertised, or the JS tier is down)"; RC=1
    fi
    # OPT/DATAPLANE-04 is the suite's only assertion that a read-denied property is absent from a data-plane GET, and it
    # reports unavailable instead of failing when `props` is not served, so a skip here would lose that assertion.
    [ -z "$FIX_COUNTER" ] || grep -qE '^ +PASS OPT/DATAPLANE-04 ' "$out" || { echo "FAIL ($label): OPT/DATAPLANE-04 must PASS (a SKIP means props is not served)"; RC=1; }
    # Needs a token: the host ignores an anonymous caller's Idempotency-Key.
    if [ -n "$FIX_COUNTER" ] && [ -n "$ALICE" ] && ! grep -qE '^ +PASS OPT/IDEM-IN-FLIGHT ' "$out"; then
      echo "FAIL ($label): OPT/IDEM-IN-FLIGHT must PASS (a SKIP means the check could not hold a run open or the key was ignored)"; RC=1
    fi
    # A Python guest row skips when the server's subset refuses its script; on this host that would hide a regression.
    if [ -f "$PYRUNNER" ]; then
      local skipped; skipped="$(grep -E '^ +SKIP OPT/PYG-' "$out")"
      http_verbs_on || skipped="$(printf '%s' "$skipped" | grep -v "feature 'verb-http-handler' not advertised")"
      [ -z "$skipped" ] || { echo "FAIL ($label): every OPT/PYG-* check must run with the Python runner present:"; echo "$skipped"; RC=1; }
      grep -qE '^ +PASS OPT/PYG-' "$out" || { echo "FAIL ($label): no OPT/PYG-* check passed with the Python runner present"; RC=1; }
    fi
    # A second run against the same host must pass everything the first did: a check that trips over the state the
    # first run left behind fails or skips here.
    if [ -n "${CONF_TWICE:-}" ]; then
      local again first lost
      say "Backend: $label (second run, same host)"
      again="$(mktemp "${TMPDIR:-/tmp}/restact-conf-again.XXXXXX")"
      conf >"$again" 2>&1 || echo "FAIL ($label): the second run against the same host failed"
      sed -i.bak 's/\x1b\[[0-9;]*m//g' "$again"; rm -f "$again.bak"
      grep -E '^ +FAIL |^[0-9]+ passed' "$again"
      first="$(passed_ids "$out")"
      [ -n "$first" ] || { echo "FAIL ($label): the first run passed no check, so the second proves nothing"; RC=1; }
      lost="$(comm -23 <(printf '%s\n' "$first") <(passed_ids "$again"))"
      [ -z "$lost" ] || { echo "FAIL ($label): passed in the first run but not in the second:"; echo "$lost"; RC=1; }
      rm -f "$again"
    fi
    rm -f "$out"
  else
    conf
    [ -z "${CONF_TWICE:-}" ] || echo "NOTE ($label): no second run against the same host; it needs a script runner and no RESTACT_CONFORMANCE_ONLY"
  fi
  # The core profile (restact#811): the same host, only the checks whose defining document is the
  # core. Every result line is labelled `core §...`, none names an extension check, and the run
  # passes. Skipped on the coupled-binding legs, which pin RESTACT_CONFORMANCE_ONLY.
  if [ -z "${RESTACT_CONFORMANCE_ONLY:-}" ]; then
    assert_core_profile "$label"
  fi
  stop_host
}

# #1092 items 1 and 2: the reserved Read-Set headers and the `restact-delegated` aud are core rules
# that only bite on a host that advertises neither targeted-invalidation nor delegated-tokens, and
# every other leg advertises both. This leg runs ONLY the core profile on such a host (eventing off,
# delegation off) and requires the whole profile to pass, discovery to withdraw both tokens, and the
# two checks to PASS (a SKIP here would mean they no longer bite). Needs the tokens (openssl).
core_minimal() {
  local label="$1"; shift
  [ -n "$ALICE" ] && [ -z "${RESTACT_CONFORMANCE_ONLY:-}" ] || return 0
  say "Core-minimal ($label)"
  local LOG disc out bad=0   # LOG: start_host's dynamic scope, so a failure keeps THIS host's log
  LOG="$(mktemp "${TMPDIR:-/tmp}/restact-conformance-coremin.XXXXXX")"
  start_host "core-minimal $label" env RESTACT_DISABLE_EVENTS=1 RESTACT_DELEGATION=off "$@"
  disc="$(curl -sf "localhost:$PORT/.well-known/restact" || true)"
  case "$disc" in *'"targeted-invalidation"'*|*'"delegated-tokens"'*) echo "FAIL ($label core-minimal): discovery still advertises targeted-invalidation or delegated-tokens"; RC=1; bad=1 ;; esac
  out="$(mktemp "${TMPDIR:-/tmp}/restact-conf-coremin.XXXXXX")"
  # RESTACT_REQUIRE_JS=0 drops the delegation-era tokens from the REQUIRE list (this host withdraws some of them).
  RESTACT_REQUIRE_JS=0 HV_REQ= conf --profile core >"$out" 2>&1 || { echo "FAIL ($label core-minimal): --profile core exited non-zero"; bad=1; }
  sed -i.bak 's/\x1b\[[0-9;]*m//g' "$out"; rm -f "$out.bak"
  for id in CORE/RESERVED-READSET-01 CORE/RESERVED-DELEG-AUD-01; do
    grep -qE "^ +PASS $id " "$out" || { echo "FAIL ($label core-minimal): $id did not PASS:"; grep "$id" "$out"; RC=1; bad=1; }
  done
  grep -E '^ +(PASS|FAIL|SKIP|WARN) CORE/RESERVED-' "$out"
  [ "$bad" -eq 0 ] || { echo "core-minimal ($label) output follows:"; cat "$out"; }
  rm -f "$out"
  stop_host
  if [ "$bad" -eq 0 ]; then rm -f "$LOG"; else echo "core-minimal host log kept: $LOG"; fi
}

# restact#1072: the delegated-schedule checks register at the host's own minimum interval (they read it from
# the 400 a below-floor registration gets) and size their quiet windows from it. A 2 s floor on the two main
# legs takes them from ~75 s to about 37 s; a stock host (floor 10 s) still gets the 10 s schedules.
export RESTACT_SCHEDULE_MIN_INTERVAL_SECS="${RESTACT_SCHEDULE_MIN_INTERVAL_SECS:-2}"

# restact#282: the suite deploys onto absent objects, so it pins the pre-ruling-125 mode explicitly (the boot warning in its log is expected).
# RESTACT_CONFORMANCE_LEGS (comma list of inproc|iso|objbind|strict|webhook|httpoff|identreal|postgres, default all, which leaves postgres out) picks the legs so scripts/ci/lanes.sh
# can run them in different lanes (restact#872). Each leg is self-contained (own tokens, data dir, host).
# Backend 1: in-process (default in-memory store), HS256 auth enabled. The suite runs twice on this host.
if leg inproc; then
CONF_TWICE=1 run_against "in-process executor" \
  env $MCP_ON RESTACT_OBJECT_BINDING=implicit ${JWT_SECRET_VAL:+RESTACT_JWT_SECRET=$JWT_SECRET_VAL} RESTACT_ADMIN_REOWN=sub:conf-operator RESTACT_ADMIN_RESET=sub:conf-operator ./target/debug/restactd
core_minimal "in-process executor" \
  env RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$JWT_SECRET_VAL" RESTACT_ADMIN_REOWN=sub:conf-operator RESTACT_ADMIN_RESET=sub:conf-operator ./target/debug/restactd
fi

# Backend 2: per-request worker process isolation (needs a durable data dir). A second run here takes 4 to 6 minutes on a
# CI runner, so only the nightly asks for it (RESTACT_CONFORMANCE_REPEAT_ISO=1).
if leg iso; then
ISO_TWICE=""; [ "${RESTACT_CONFORMANCE_REPEAT_ISO:-}" != 1 ] || ISO_TWICE=1
DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-conf-iso.XXXXXX")"
CONF_TWICE="$ISO_TWICE" run_against "process-isolation worker" \
  env $MCP_ON RESTACT_OBJECT_BINDING=implicit RESTACT_POLICY_INHERITANCE=1 RESTACT_ISOLATION=process RESTACT_DATA_DIR="$DATA" ${JWT_SECRET_VAL:+RESTACT_JWT_SECRET=$JWT_SECRET_VAL} \
  RESTACT_ADMIN_REOWN=sub:conf-operator RESTACT_ADMIN_RESET=sub:conf-operator ./target/debug/restactd
rm -rf "$DATA"
DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-conf-iso.XXXXXX")"
core_minimal "process-isolation worker" \
  env RESTACT_OBJECT_BINDING=implicit RESTACT_POLICY_INHERITANCE=1 RESTACT_ISOLATION=process RESTACT_DATA_DIR="$DATA" RESTACT_JWT_SECRET="$JWT_SECRET_VAL" \
  RESTACT_ADMIN_REOWN=sub:conf-operator RESTACT_ADMIN_RESET=sub:conf-operator ./target/debug/restactd
rm -rf "$DATA"
fi

# The strict binding mode (restact#214, #242). The shared fixtures deploy onto absent objects, which a
# coupled host refuses, so these legs run only the object-binding items, with no fixture setup, and
# require the `object-binding` token so a leg that stops advertising it fails instead of skipping.
# strict runs once per executor backend: in-process and under process isolation.
if [ -n "$ALICE" ] && leg objbind; then
  export RESTACT_CONFORMANCE_ONLY='OPT/OBJBIND,OPT/DELETE-REFUSE,AUTHZ/FRESHKEY,AUTHZ/REDEPLOY-NONREADER,AUTHZ/WRITE-AUTHORITY,AUTHZ/CASCADE,AUTHZ/ANCESTOR-CLAIM,AUTHZ/ROOT-SCOPE' RESTACT_CONFORMANCE_NO_SETUP=1
  CONF_REQUIRE=object-binding,ancestor-creation-guard HV_REQ=
  run_against "strict binding, in-process executor" \
    env RESTACT_OBJECT_BINDING=strict RESTACT_JWT_SECRET="$JWT_SECRET_VAL" RESTACT_ADMIN_RESET=sub:conf-operator ./target/debug/restactd
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-conf-iso.XXXXXX")"
  run_against "strict binding, process-isolation worker" \
    env RESTACT_OBJECT_BINDING=strict RESTACT_ISOLATION=process RESTACT_DATA_DIR="$DATA" RESTACT_JWT_SECRET="$JWT_SECRET_VAL" RESTACT_ADMIN_RESET=sub:conf-operator ./target/debug/restactd
  rm -rf "$DATA"
  unset RESTACT_CONFORMANCE_ONLY RESTACT_CONFORMANCE_NO_SETUP CONF_REQUIRE HV_REQ
fi

# A strict-binding host with the normal fixture setup. The checks that deploy a verb must first create the object its
# route hangs from, or a strict host refuses the deploy before the check measures anything; the coupled-binding leg above
# skips that setup, so only this leg catches it. Each run must pass with no failure: the core profile, the HTTP-verb
# checks, the object read tier and the checks that run a coupled variant (hook code owner-only, delegated rollback
# restamp, the three grantee checks). A check that skips by design under a coupled mode is not a failure. The in-process
# run also holds RESTACT_CONSISTENCY=atomic-invocation, so CONS/ATOMIC-DISCARD runs under a strict host, where its
# probe's object already exists. It runs a second time on that host, where the first run's writes are still stored.
# With RULES the host has folder rules too, and runs only the checks that need both (AUTHZ/CREATOR-NO-VERB).
strict_leg() { # LABEL ISO ATOMIC [RULES]
  local label="$1" iso="$2" atomic="$3" rules="${4:-}" out data run
  local runs="core ${atomic:+atomic-again} http-verbs read-tier coupled-authz object-delete"
  [ -z "$rules" ] || runs=create-right
  say "Strict binding, full setup${rules:+, folder rules} ($label)"
  data="$(mktemp -d "${TMPDIR:-/tmp}/restact-conf-strict.XXXXXX")"
  start_host "strict $label" \
    env $MCP_ON RESTACT_OBJECT_BINDING=strict RESTACT_JWT_SECRET="$JWT_SECRET_VAL" RESTACT_ADMIN_REOWN=sub:conf-operator \
    RESTACT_ADMIN_RESET=sub:conf-operator RESTACT_DATA_DIR="$data" ${rules:+RESTACT_POLICY_INHERITANCE=1} ${iso:+RESTACT_ISOLATION=process} \
    ${atomic:+RESTACT_CONSISTENCY=atomic-invocation} ./target/debug/restactd
  for run in $runs; do
    out="$(mktemp "${TMPDIR:-/tmp}/restact-conf-strictout.XXXXXX")"
    case "$run" in
      core) conf --profile core >"$out" 2>&1 || echo "FAIL ($label strict $run): the run failed" ;;
      atomic-again) RESTACT_CONFORMANCE_ONLY=CONS/ATOMIC-DISCARD conf >"$out" 2>&1 || echo "FAIL ($label strict $run): the run failed" ;;
      http-verbs) RESTACT_CONFORMANCE_ONLY=OPT/HTTPV conf >"$out" 2>&1 || echo "FAIL ($label strict $run): the run failed" ;;
      read-tier) RESTACT_CONFORMANCE_ONLY='OBJ/READ-TIER-GET' conf >"$out" 2>&1 || echo "FAIL ($label strict $run): the run failed" ;;
      coupled-authz) RESTACT_CONFORMANCE_ONLY='AUTHZ/HOOK-CODE-OWNER-ONLY,AUTHZ/DELEG-ROLLBACK-RESTAMP,AUTHZ/REDEPLOY-NONGRANTEE-403,AUTHZ/REDEPLOY-NONREADER-409,AUTHZ/REDEPLOY-GRANTEE,AUTHZ/REDEPLOY-MANAGE-403,OPT/VERB-OWNED-04' conf >"$out" 2>&1 || echo "FAIL ($label strict $run): the run failed" ;;
      # A strict host advertises object-delete, so its OPT/OBJDELETE-* checks must PASS, not skip.
      object-delete) RESTACT_CONFORMANCE_ONLY='OPT/OBJDELETE,OPT/OBJREMOVEBYTES' conf >"$out" 2>&1 || echo "FAIL ($label strict $run): the run failed" ;;
      create-right) RESTACT_CONFORMANCE_ONLY='AUTHZ/CREATE-,AUTHZ/CREATOR' CONF_REQUIRE=object-create-policy,creator-matcher,object-binding \
        conf >"$out" 2>&1 || echo "FAIL ($label strict $run): the run failed" ;;
    esac
    sed -i.bak 's/\x1b\[[0-9;]*m//g' "$out"; rm -f "$out.bak"
    grep -E '^ +FAIL ' "$out"
    if grep -qE '^ +FAIL ' "$out"; then RC=1; fi
    echo "  strict $label $run: $(grep -E '^[0-9]+ passed' "$out")"
    case "$run" in
      core) [ -z "$atomic" ] || grep -qE '^ +PASS CONS/ATOMIC-DISCARD ' "$out" || { echo "FAIL ($label strict $run): CONS/ATOMIC-DISCARD must PASS"; RC=1; } ;;
      atomic-again) grep -qE '^ +PASS CONS/ATOMIC-DISCARD ' "$out" || { echo "FAIL ($label strict $run): CONS/ATOMIC-DISCARD must PASS again"; RC=1; } ;;
      http-verbs) grep -qE '^ +PASS OPT/HTTPV-' "$out" || { echo "FAIL ($label strict $run): no OPT/HTTPV-* check passed (all skipped proves nothing)"; RC=1; } ;;
      read-tier) grep -qE '^ +PASS OBJ/READ-TIER-GET ' "$out" || { echo "FAIL ($label strict $run): OBJ/READ-TIER-GET must PASS"; RC=1; } ;;
      object-delete)
        for id in OPT/OBJDELETE-01 OPT/OBJDELETE-READ OPT/OBJDELETE-STRICT OPT/OBJDELETE-PATTERN OPT/OBJDELETE-AUTHORITY OPT/OBJDELETE-NOTFOUND OPT/OBJDELETE-FUNCTION OPT/OBJREMOVEBYTES-01; do
          grep -qE "^ +PASS $id " "$out" || { echo "FAIL ($label strict $run): $id must PASS (object-delete and object-binary-write are advertised)"; RC=1; }
        done ;;
      coupled-authz)
        for id in AUTHZ/HOOK-CODE-OWNER-ONLY AUTHZ/DELEG-ROLLBACK-RESTAMP AUTHZ/REDEPLOY-NONGRANTEE-403 AUTHZ/REDEPLOY-NONREADER-409 AUTHZ/REDEPLOY-GRANTEE AUTHZ/REDEPLOY-MANAGE-403 OPT/VERB-OWNED-04; do
          grep -qE "^ +PASS $id " "$out" || { echo "FAIL ($label strict $run): $id must PASS (a SKIP means its coupled variant did not run)"; RC=1; }
        done ;;
      create-right)
        for id in AUTHZ/CREATE-RIGHT-ONLY \
            AUTHZ/CREATE-EXACT \
            AUTHZ/CREATE-REFUSED-FORMS \
            AUTHZ/CREATOR-OWN \
            AUTHZ/CREATOR-NOT-OTHERS \
            AUTHZ/CREATOR-REFUSED-FORMS \
            AUTHZ/CREATOR-NO-VERB; do
          grep -qE "^ +PASS $id " "$out" || { echo "FAIL ($label strict $run): $id must PASS"; RC=1; }
        done ;;
    esac
    grep -E '^(fatal|error)' "$out" || true
    rm -f "$out"
  done
  stop_host
  rm -rf "$data"
}
if [ -n "$ALICE" ] && leg strict; then
  strict_leg "in-process executor" "" 1
  strict_leg "process-isolation worker" 1 ""
  strict_leg "in-process executor" "" "" 1
  strict_leg "process-isolation worker" 1 "" 1
fi

# Webhook verification (HTTP Verbs extension) and the secrets at /secrets. The other legs boot no secrets backend, so these
# checks cannot run there: those legs check that nothing is at /secrets (OPT/SECRETS-ABSENT). This leg boots one, on each
# executor, runs only them and the discovery check that lists the schemes,
# and REQUIRES the token: a host that does not advertise `webhook-verification` fails the leg instead of skipping,
# and so does a check that skips for want of the backend. Needs the tokens (openssl) and the http-probe fixture.
webhook_leg() {
  local label="$1" iso="$2" out sec data llm_port=$((PORT + 40))
  say "Webhook verification ($label)"
  # The runner plays the model provider on this port of localhost, which the host may reach (OPT/SECRETS-BIND-CONNECTOR).
  while test_host_port_in_use "$llm_port"; do llm_port=$((llm_port + 1)); done
  data="$(mktemp -d "${TMPDIR:-/tmp}/restact-conf-wh.XXXXXX")"
  mkdir -p "$data/sec" "$data/store"; chmod 700 "$data/sec"; printf '{}' > "$data/sec/secrets.json"; chmod 600 "$data/sec/secrets.json"
  sec="$data/sec/secrets.json"
  start_host "webhook $label" \
    env RESTACT_MCP=1 RESTACT_VERB_HTTP_HANDLERS=on RESTACT_WEBHOOK_VERIFICATION=on RESTACT_OBJECT_BINDING=implicit \
    RESTACT_JWT_SECRET="$JWT_SECRET_VAL" RESTACT_DATA_DIR="$data/store" ${iso:+RESTACT_ISOLATION=process} \
    RESTACT_SECRETS_URL="file:$sec" RESTACT_POLICY_INHERITANCE=1 \
    RESTACT_EGRESS_ALLOW="localhost:$llm_port" RESTACT_EGRESS_ALLOW_LOOPBACK=1 RESTACT_EGRESS_CONNECTOR_PREFIX='ws/{ws}/connectors' \
    ./target/debug/restactd
  out="$(mktemp "${TMPDIR:-/tmp}/restact-conf-whout.XXXXXX")"
  RESTACT_CONFORMANCE_ONLY='OPT/WEBHOOK,OPT/HTTPV-DISCOVERY-SERVICE,OPT/SECRETS,AUTHZ/DELEG-SECRET' RESTACT_CONFORMANCE_NO_SETUP=1 \
    RESTACT_CONFORMANCE_WEBHOOK_OWNER=alice RESTACT_CONFORMANCE_LLM_PORT="$llm_port" \
    CONF_REQUIRE=llm-connector,webhook-verification,secrets-management,object-policy-inheritance,ancestor-creation-guard,inherited-matcher conf >"$out" 2>&1 || echo "FAIL ($label webhook): the webhook checks failed"
  sed -i.bak 's/\x1b\[[0-9;]*m//g' "$out"; rm -f "$out.bak"
  grep -E '^ +(PASS|FAIL|SKIP|WARN) ' "$out"
  for id in OPT/SECRETS-CRUD OPT/SECRETS-MERGE OPT/SECRETS-REFUSED-BODY OPT/SECRETS-NAMES OPT/SECRETS-METHODS \
      OPT/SECRETS-QUERY OPT/SECRETS-WSCOPE OPT/SECRETS-SYNC OPT/SECRETS-BIRTH-POLICY OPT/SECRETS-POLICY-FORMS \
      OPT/SECRETS-CREATE-AUTHORITY OPT/SECRETS-LATER-ANCHOR OPT/SECRETS-OBJECT-APART OPT/SECRETS-PRECONDITION \
      OPT/SECRETS-PRECONDITION-NONREADER OPT/SECRETS-HIDDEN OPT/SECRETS-CREDENTIALS OPT/SECRETS-SUBTOKEN \
      OPT/SECRETS-LIST OPT/SECRETS-UNLISTED OPT/SECRETS-FACET OPT/SECRETS-CODE OPT/SECRETS-NO-HOOK \
      OPT/SECRETS-LISTS-CONNECTORS OPT/SECRETS-LISTS-VERIFIERS OPT/SECRETS-BIND-WEBHOOK OPT/SECRETS-INHERITED-USE \
      OPT/SECRETS-VALUE-HIDDEN \
      AUTHZ/DELEG-SECRET-VALUE; do
    grep -qE "^ +PASS $id " "$out" || { echo "FAIL ($label webhook): $id must PASS"; RC=1; }
  done
  # Under process isolation restactd refuses every completion, so there the check can only skip for that.
  if [ -z "$iso" ]; then
    grep -qE '^ +PASS OPT/SECRETS-BIND-CONNECTOR ' "$out" || { echo "FAIL ($label webhook): OPT/SECRETS-BIND-CONNECTOR must PASS"; RC=1; }
  else
    grep -qE '^ +SKIP OPT/SECRETS-BIND-CONNECTOR .*typed-call-unavailable-under-isolation' "$out" || { echo "FAIL ($label webhook): OPT/SECRETS-BIND-CONNECTOR must SKIP for typed-call-unavailable-under-isolation"; RC=1; }
  fi
  if grep -E '^ +PASS (OPT/SECRETS|AUTHZ/DELEG-SECRET)[^ ]* .*not advertised' "$out"; then echo "FAIL ($label webhook): a secrets check left a part out for want of a feature"; RC=1; fi
  if [ "$(grep -cE '^ +PASS OPT/WEBHOOK-' "$out")" -ne 6 ]; then echo "FAIL ($label webhook): all six OPT/WEBHOOK-* checks must PASS (a SKIP here means the leg proves nothing)"; RC=1; fi
  grep -E '^(fatal|error)' "$out" || true
  rm -f "$out"
  stop_host
  rm -rf "$data"
}
if [ -n "$ALICE" ] && leg webhook; then
  webhook_leg "in-process executor" ""
  webhook_leg "process-isolation worker" 1
fi

# A host with the switch off (ADR-0161 D1): the token is not advertised, so OPT/HTTPV-ABSENT runs instead of skipping. The
# default hosts above offer the token, so this leg is the only place the absent-token refusals are exercised. It requires
# that check to PASS, so a host that starts advertising the token fails the leg rather than skipping.
httpoff_leg() {
  local label="$1" iso="$2" out data
  say "HTTP verbs off ($label)"
  data="$(mktemp -d "${TMPDIR:-/tmp}/restact-conf-httpoff.XXXXXX")"
  start_host "httpoff $label" \
    env RESTACT_VERB_HTTP_HANDLERS=0 RESTACT_OBJECT_BINDING=implicit ${JWT_SECRET_VAL:+RESTACT_JWT_SECRET=$JWT_SECRET_VAL} \
    RESTACT_DATA_DIR="$data" ${iso:+RESTACT_ISOLATION=process} ./target/debug/restactd
  out="$(mktemp "${TMPDIR:-/tmp}/restact-conf-httpoffout.XXXXXX")"
  HV_REQ= RESTACT_CONFORMANCE_ONLY='OPT/HTTPV-ABSENT' RESTACT_CONFORMANCE_NO_SETUP=1 conf >"$out" 2>&1 || echo "FAIL ($label httpoff): the absent-token check failed"
  sed -i.bak 's/\x1b\[[0-9;]*m//g' "$out"; rm -f "$out.bak"
  grep -E '^ +(PASS|FAIL|SKIP|WARN) ' "$out"
  grep -qE '^ +PASS OPT/HTTPV-ABSENT ' "$out" || { echo "FAIL ($label httpoff): OPT/HTTPV-ABSENT must PASS (a SKIP means the token is advertised)"; RC=1; }
  grep -E '^(fatal|error)' "$out" || true
  rm -f "$out"
  stop_host
  rm -rf "$data"
}
if leg httpoff; then
  httpoff_leg "in-process executor" ""
  httpoff_leg "process-isolation worker" 1
fi

# A host that discloses the real identity (ADR-0173 D1): the default legs are pairwise, so IDENT/REAL skips there.
# This leg runs the identity checks against a disclosing host and REQUIRES `identity-real` and IDENT/REAL to PASS (a SKIP
# would mean the host stopped advertising it); the pairwise-only checks must SKIP, not fail. Needs the tokens (openssl).
identreal_leg() {
  local label="$1" iso="$2" out data
  say "Disclosing host ($label)"
  data="$(mktemp -d "${TMPDIR:-/tmp}/restact-conf-identreal.XXXXXX")"
  start_host "identreal $label" \
    env RESTACT_OBJECT_BINDING=implicit RESTACT_IDENTITY_DISCLOSE_REAL=1 RESTACT_JWT_SECRET="$JWT_SECRET_VAL" \
    RESTACT_DATA_DIR="$data" ${iso:+RESTACT_ISOLATION=process} ./target/debug/restactd
  out="$(mktemp "${TMPDIR:-/tmp}/restact-conf-identrealout.XXXXXX")"
  HV_REQ= RESTACT_CONFORMANCE_ONLY='IDENT/,AUTHZ/DELEG-ACTOR,OBJ/SET-SUBJECT,DISC/IDENTITY' RESTACT_CONFORMANCE_NO_SETUP=1 \
    CONF_REQUIRE=identity-real,identity-subject-kind conf >"$out" 2>&1 || echo "FAIL ($label identreal): the identity checks failed"
  sed -i.bak 's/\x1b\[[0-9;]*m//g' "$out"; rm -f "$out.bak"
  grep -E '^ +(PASS|FAIL|SKIP|WARN) ' "$out"
  grep -qE '^ +PASS IDENT/REAL ' "$out" || { echo "FAIL ($label identreal): IDENT/REAL must PASS (a SKIP means identity-real is not advertised)"; RC=1; }
  grep -qE '^ +PASS IDENT/PAIRWISE|^ +FAIL IDENT/PAIRWISE' "$out" && { echo "FAIL ($label identreal): IDENT/PAIRWISE must SKIP on a disclosing host"; RC=1; }
  grep -E '^(fatal|error)' "$out" || true
  rm -f "$out"
  stop_host
  rm -rf "$data"
}
if [ -n "$ALICE" ] && leg identreal; then
  identreal_leg "in-process executor" ""
  identreal_leg "process-isolation worker" 1
fi

# A host on PostgreSQL, on each executor backend, each on an empty database of its own. The suite runs once per host: that it
# can run twice on one host is the inproc leg's to prove.
if [ -n "$PG_LEG" ]; then
  pg_fresh_db || exit 2
  run_against "PostgreSQL, in-process executor" \
    env $MCP_ON RESTACT_DATABASE_URL="$PG_URL" RESTACT_PG_ALLOW_PLAINTEXT=1 RESTACT_OBJECT_BINDING=implicit ${JWT_SECRET_VAL:+RESTACT_JWT_SECRET=$JWT_SECRET_VAL} \
    RESTACT_ADMIN_REOWN=sub:conf-operator RESTACT_ADMIN_RESET=sub:conf-operator ./target/debug/restactd
  # The next host overwrites $LOG.
  [ "$RC" -eq 0 ] || { cp "$LOG" "$LOG.inproc"; echo "in-process host log kept: $LOG.inproc"; }
  pg_fresh_db || exit 2
  run_against "PostgreSQL, process-isolation worker" \
    env $MCP_ON RESTACT_DATABASE_URL="$PG_URL" RESTACT_PG_ALLOW_PLAINTEXT=1 RESTACT_OBJECT_BINDING=implicit RESTACT_POLICY_INHERITANCE=1 RESTACT_ISOLATION=process \
    ${JWT_SECRET_VAL:+RESTACT_JWT_SECRET=$JWT_SECRET_VAL} RESTACT_ADMIN_REOWN=sub:conf-operator RESTACT_ADMIN_RESET=sub:conf-operator ./target/debug/restactd
  pg_drop_db
fi

[ "$RC" -eq 0 ] && say "conformance passed on all backends" || say "conformance FAILED on a backend (host log kept: $LOG)"
exit "$RC"
