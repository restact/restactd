#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Phase 4 Milestone C-3 — per-tenant quota test (ADR-0016 / draft §Security).
#
# Starts the host with a small per-principal invocation cap and confirms the
# fail-closed circuit breaker: the anonymous tenant gets N calls, then 429 with
# restact_code=quota. (RESTACT_QUOTA_FUEL caps cumulative compute the same way.)
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
LOG="${TMPDIR:-/tmp}/restact-quota.log"
PASS=0; FAIL=0; HOST=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; }
trap cleanup EXIT

code() { # code <desc> <want> <curl-args...>
  local desc="$1" want="$2"; shift 2
  local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"
  [ "$c" = "$want" ] && ok "$desc (HTTP $c)" || bad "$desc — wanted $want, got $c"
}

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 408 a deploy-and-call (restact#342)

say "Build + start host (RESTACT_QUOTA_CALLS=3)"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
( cd examples/demo && cargo component build --release >/dev/null 2>&1 ) || { echo "demo build failed"; exit 2; }
RESTACT_QUOTA_CALLS=3 RESTACT_DEMO_WASM="$DEMO" ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
# MIN-15: fail loudly if the host never came up, rather than running every assertion
# against a dead host (a cascade of unrelated failures that hides the real cause).
curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 || { echo "host did not start (see $LOG)"; cat "$LOG" 2>/dev/null; exit 2; }

say "Anonymous tenant: 3 calls allowed, then fail-closed"
code "call 1 -> 200" 200 -X POST --data-binary 'echo a' "$B/v1/demo:run"
code "call 2 -> 200" 200 -X POST --data-binary 'echo b' "$B/v1/demo:run"
code "call 3 -> 200" 200 -X POST --data-binary 'echo c' "$B/v1/demo:run"
code "call 4 -> 429 (quota)" 429 -X POST --data-binary 'echo d' "$B/v1/demo:run"
body4="$(curl -gs -X POST --data-binary 'echo e' "$B/v1/demo:run")"
case "$body4" in *'"restact_code":"quota"'*) ok "over-quota body carries restact_code=quota" ;; *) bad "expected quota code, got: $body4" ;; esac

# Data-plane writes are metered too (ADR-0023 / review H-sec3): once the call
# cap is hit, PUT /v1/<obj> is refused, bounding an unauthenticated disk-fill.
code "data-plane PUT over quota -> 429" 429 -X PUT -H 'content-type: application/json' -d '{"a":"b"}' "$B/v1/qobj/1"
# MOD-D1: a wasm DEPLOY is metered too — an over-quota tenant can't keep deploying
# verbs (denial-of-wallet / disk exhaustion), just like data-plane writes.
code "wasm deploy over quota -> 429" 429 -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=qd:op&$WALL"

# Windowed quota (ADR-0057): with RESTACT_QUOTA_WINDOW_SECS set, a tripped tenant
# recovers once the window elapses (lazy reset — no restart / admin reset needed),
# and the cap re-enforces inside the new window.
say "Windowed quota: RESTACT_QUOTA_CALLS=2 RESTACT_QUOTA_WINDOW_SECS=2"
kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
RESTACT_QUOTA_CALLS=2 RESTACT_QUOTA_WINDOW_SECS=2 RESTACT_DEMO_WASM="$DEMO" ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 || { echo "windowed host did not start (see $LOG)"; cat "$LOG" 2>/dev/null; exit 2; }
code "windowed call 1 -> 200" 200 -X POST --data-binary 'echo a' "$B/v1/demo:run"
code "windowed call 2 -> 200" 200 -X POST --data-binary 'echo b' "$B/v1/demo:run"
code "windowed call 3 -> 429 (tripped)" 429 -X POST --data-binary 'echo c' "$B/v1/demo:run"
# ADR-0057 signaling: the windowed 429 names the tripped dimension in its detail
# and carries an honest window-aware Retry-After (≤ the 2s window), not the
# generic advisory 1s stamp.
resp="$(curl -gsi -X POST --data-binary 'echo c2' "$B/v1/demo:run")"
case "$resp" in
  *'per-tenant calls quota exhausted; window resets in ~'*) ok "429 detail names the calls dimension + rollover" ;;
  *) bad "429 detail should name calls + rollover, got: $(printf '%s' "$resp" | tail -1)" ;;
esac
ra="$(printf '%s' "$resp" | tr -d '\r' | awk -F': ' 'tolower($1)=="retry-after"{print $2}')"
case "$ra" in
  1|2) ok "Retry-After is window-aware ($ra s <= 2s window)" ;;
  *) bad "Retry-After: want 1 or 2, got '$ra'" ;;
esac
grep -q 'quota: .*window=2s' "$LOG" && ok "startup echoes the resolved quota posture" \
  || bad "startup quota echo missing (see $LOG)"
sleep 3
code "after the window elapses -> 200 (recovered, no restart)" 200 -X POST --data-binary 'echo d' "$B/v1/demo:run"
code "second call in the new window -> 200" 200 -X POST --data-binary 'echo e' "$B/v1/demo:run"
code "third call in the new window -> 429 (cap re-enforces)" 429 -X POST --data-binary 'echo f' "$B/v1/demo:run"

# --- Hook metering parity -------------------------------------------------------
# A lifecycle hook's compute is charged to its REGISTRANT's quota ledger identically on both
# executor backends, and a registrant already over quota gets no further hook compute on either.
# The hook here fires from a verb's in-verb `obj.setAt` (the path that runs inside the worker
# under process isolation), not from a data-plane PUT.
#
# (A deploy debits 50M fuel, so the 150M cap fits bob's two deploys and falls to his first hook run.)
# bob registers an onChange hook that burns fuel; alice's verb writes the hooked object. With a
# per-principal fuel cap that one hook run exceeds:
#   (1) control: the first hook run lands (so the hook and the verb write are live);
#   (2) bob's ledger was charged: bob's own next invocation is 429 quota;
#   (3) bob is over quota, so a second write by alice does not run the hook again.
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
SECRET="test-secret-$$-padding-to-32-bytes"
JSH='Content-Type: text/javascript'
HQ_CAP="${HQ_FUEL_CAP:-150000000}"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to mint JWTs"; exit 2; }
[ -f "$JS_RUNNER" ] || { echo "this test needs the JS runner ($JS_RUNNER); run scripts/build-js-runner.sh"; exit 2; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — must NOT contain *$w*, got '$g'";; *) ok "$d";; esac; }

hook_quota_matrix() { # hook_quota_matrix <label> [KEY=VAL env...]
  local p="$1"; shift
  local A="Authorization: Bearer $(mint alice)" Bo="Authorization: Bearer $(mint bob)"
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  local data; data="$(mktemp -d "${TMPDIR:-/tmp}/restact-quota-hook.XXXXXX")"
  env RESTACT_DATA_DIR="$data" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_JWT_SECRET="$SECRET" \
      RESTACT_OBJECT_BINDING=implicit RESTACT_QUOTA_FUEL="$HQ_CAP" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "[$p] host failed to start (see $LOG)"; rm -rf "$data"; return 1; }

  # bob's hook: burn fuel, then count itself on a separate object. bob's other verb is the probe
  # of his own ledger.
  local HOOKSRC='function invoke(i){ var x=0; for(var k=0;k<'"${HQ_SPIN:-300000}"';k++){ x=(x+k)%1000003; } var n=parseInt(obj.getAt("hqlog","n")||"0",10)+1; obj.setAt("hqlog","n",String(n)); return String(x); }'
  local PINGSRC='function invoke(i){ return "pong"; }'
  local POKESRC='function invoke(i){ obj.setAt("hq/w","c",String(i)); return "ok"; }'
  code "[$p] bob deploys hq/{id}:onChange" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$HOOKSRC" "$B/v1/modules?verb=hq/%7Bid%7D:onChange&kind=action&object=allow&lang=text/javascript&$WALL"
  code "[$p] bob deploys bobping:ping" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$PINGSRC" "$B/v1/modules?verb=bobping:ping&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] alice deploys poke:go" 201 -X POST -H "$A" -H "$JSH" --data-binary "$POKESRC" "$B/v1/modules?verb=poke:go&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
  code "[$p] alice creates hq/w" 204 -X PUT -H "$A" -H 'Content-Type: application/json' -d '{"c":"0"}' "$B/v1/hq/w"
  code "[$p] control: bob can invoke before any hook has run" 200 -X POST -H "$Bo" --data-binary 'x' "$B/v1/bobping:ping"

  code "[$p] alice's verb write fires the hook -> 200" 200 -X POST -H "$A" --data-binary 'one' "$B/v1/poke:go"
  body "[$p] control: the hook ran once (intercept is live)" '"n":"1"' -H "$Bo" "$B/v1/hqlog"
  code "[$p] the hook's compute was charged to bob: his next invocation is 429" 429 -X POST -H "$Bo" --data-binary 'x' "$B/v1/bobping:ping"

  code "[$p] alice's second write -> 200 (the verb itself is alice's, in quota)" 200 -X POST -H "$A" --data-binary 'two' "$B/v1/poke:go"
  body "[$p] over-quota registrant: the hook did not run again" '"n":"1"' -H "$Bo" "$B/v1/hqlog"
  nbody "[$p] ... and the counter never advanced" '"n":"2"' -H "$Bo" "$B/v1/hqlog"
  rm -rf "$data"
}

# --- Metering gaps under process isolation ------------------------------------------
# Compute is charged to the right ledger whether the run finished, hit its time limit, or lost its
# code mid-run, and a registrant who crosses the cap mid-invocation gets no further hook compute.
hq_start() { # hq_start <label> <quota-fuel> [KEY=VAL env...]
  local p="$1" cap="$2"; shift 2
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  HQ_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-quota-hook.XXXXXX")"
  env RESTACT_DATA_DIR="$HQ_DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_JWT_SECRET="$SECRET" \
      RESTACT_OBJECT_BINDING=implicit RESTACT_QUOTA_FUEL="$cap" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "[$p] host failed to start (see $LOG)"; rm -rf "$HQ_DATA"; return 1; }
}
secs() { # secs <desc> <min-seconds> <curl-args...>: the call took at least that long (the spin really ran)
  local d="$1" min="$2"; shift 2
  local t; t="$(curl -gs -o /dev/null -w '%{time_total}' "$@")"
  awk -v t="$t" -v m="$min" 'BEGIN{exit !(t+0>=m+0)}' && ok "$d (${t}s)" || bad "$d — wanted >= ${min}s, took ${t}s"
}

timeout_matrix() { # timeout_matrix <label> [KEY=VAL env...]: a run cut off at its time limit is still charged
  local p="$1"; shift
  local A="Authorization: Bearer $(mint alice)" Bo="Authorization: Bearer $(mint bob)" Ca="Authorization: Bearer $(mint carol)"
  # The fuel ceiling is lifted far above anything 20s of wall clock can burn (the default 100G is
  # ~11s of QuickJS on a fast CPU), so the wall clock, not the instruction budget, ends the spin.
  hq_start "$p" 2000000000 RESTACT_MAX_VERB_WALL_MS=20000 RESTACT_WORKER_TIMEOUT_MS=20000 RESTACT_MAX_VERB_FUEL=100000000000000 "$@" || return 1
  local TW='wall_ms=20000&fuel=100000000000000'
  local SPIN='function invoke(i){ while(true){} }' PING='function invoke(i){ return "pong"; }'
  local POKE='function invoke(i){ obj.setAt("hq/w","c",String(i)); return "ok"; }'
  code "[$p] bob deploys a hook that spins to its time limit" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$SPIN" "$B/v1/modules?verb=hq/%7Bid%7D:onChange&kind=action&object=allow&lang=text/javascript&$TW"
  code "[$p] bob deploys bobping:ping" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$PING" "$B/v1/modules?verb=bobping:ping&kind=action&exec=public&lang=text/javascript&$TW"
  code "[$p] alice deploys poke:go" 201 -X POST -H "$A" -H "$JSH" --data-binary "$POKE" "$B/v1/modules?verb=poke:go&kind=action&exec=public&object=allow&lang=text/javascript&$TW"
  code "[$p] carol deploys spin:go (her own verb spins to its time limit)" 201 -X POST -H "$Ca" -H "$JSH" --data-binary "$SPIN" "$B/v1/modules?verb=spin:go&kind=action&exec=public&lang=text/javascript&$TW"
  code "[$p] carol deploys carolping:ping" 201 -X POST -H "$Ca" -H "$JSH" --data-binary "$PING" "$B/v1/modules?verb=carolping:ping&kind=action&exec=public&lang=text/javascript&$TW"
  code "[$p] alice creates hq/w" 204 -X PUT -H "$A" -H 'Content-Type: application/json' -d '{"c":"0"}' "$B/v1/hq/w"
  code "[$p] control: bob can invoke" 200 -X POST -H "$Bo" --data-binary x "$B/v1/bobping:ping"
  code "[$p] control: carol can invoke" 200 -X POST -H "$Ca" --data-binary x "$B/v1/carolping:ping"

  secs "[$p] alice's write fires bob's spinning hook (the hook really ran to its limit)" 18 -X POST -H "$A" --data-binary one "$B/v1/poke:go"
  code "[$p] a hook cut off at its time limit is charged to its registrant: bob's next call is 429" 429 -X POST -H "$Bo" --data-binary x "$B/v1/bobping:ping"
  code "[$p] ... and alice, who only wrote, is not charged for it" 200 -X POST -H "$A" --data-binary two "$B/v1/poke:go"

  secs "[$p] carol invokes her own spinning verb (it really ran to its limit)" 18 -X POST -H "$Ca" --data-binary x "$B/v1/spin:go"
  code "[$p] an invocation cut off at its time limit is charged to its caller: carol's next call is 429" 429 -X POST -H "$Ca" --data-binary x "$B/v1/carolping:ping"
  rm -rf "$HQ_DATA"
}

undeploy_matrix() { # undeploy_matrix <label> [KEY=VAL env...]: a hook that finishes after its code is deleted is still charged
  local p="$1"; shift
  local A="Authorization: Bearer $(mint alice)" Bo="Authorization: Bearer $(mint bob)"
  hq_start "$p" 1000000000 RESTACT_MAX_VERB_WALL_MS=60000 RESTACT_WORKER_TIMEOUT_MS=60000 RESTACT_MAX_VERB_FUEL=100000000000000 "$@" || return 1
  local W='wall_ms=60000&fuel=100000000000000'
  # Finite but long: spins for 6s of wall clock whatever the CPU speed (burns well over the cap;
  # the fuel ceiling is lifted as in timeout_matrix so no CPU runs out of fuel first), then
  # returns normally.
  local LONG='function invoke(i){ var x=0, e=Date.now()+6000; while(Date.now()<e){ for(var k=0;k<200000;k++){ x=(x+k)%1000003; } } obj.setAt("hqlog","n","1"); return String(x); }'
  local PING='function invoke(i){ return "pong"; }' POKE='function invoke(i){ obj.setAt("hq/w","c",String(i)); return "ok"; }'
  code "[$p] bob deploys a long-running hook" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$LONG" "$B/v1/modules?verb=hq/%7Bid%7D:onChange&kind=action&object=allow&lang=text/javascript&$W"
  code "[$p] bob deploys bobping:ping" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$PING" "$B/v1/modules?verb=bobping:ping&kind=action&exec=public&lang=text/javascript&$W"
  code "[$p] alice deploys poke:go" 201 -X POST -H "$A" -H "$JSH" --data-binary "$POKE" "$B/v1/modules?verb=poke:go&kind=action&exec=public&object=allow&lang=text/javascript&$W"
  code "[$p] alice creates hq/w" 204 -X PUT -H "$A" -H 'Content-Type: application/json' -d '{"c":"0"}' "$B/v1/hq/w"
  code "[$p] control: bob can invoke" 200 -X POST -H "$Bo" --data-binary x "$B/v1/bobping:ping"

  local t0 t1; t0=$(date +%s)
  curl -gs -o /dev/null -X POST -H "$A" --data-binary one "$B/v1/poke:go" &
  local poke=$!
  sleep 1.5
  code "[$p] bob deletes the hook's code while it is running" 204 -X DELETE -H "$Bo" "$B/v1/hq/{id}:onChange/code"
  wait "$poke"; t1=$(date +%s)
  [ $((t1 - t0)) -ge 3 ] && ok "[$p] control: the run outlasted the delete ($((t1 - t0))s)" \
    || bad "[$p] the hook finished in $((t1 - t0))s, before the delete could land mid-run"
  code "[$p] the run is charged to bob although its code was deleted mid-run: his next call is 429" 429 -X POST -H "$Bo" --data-binary x "$B/v1/bobping:ping"
  rm -rf "$HQ_DATA"
}

cap_in_invocation_matrix() { # cap_in_invocation_matrix <label> [KEY=VAL env...]
  local p="$1"; shift
  local A="Authorization: Bearer $(mint alice)" Bo="Authorization: Bearer $(mint bob)"
  hq_start "$p" "$HQ_CAP" "$@" || return 1
  local HOOKSRC='function invoke(i){ var x=0; for(var k=0;k<'"${HQ_SPIN:-300000}"';k++){ x=(x+k)%1000003; } var n=parseInt(obj.getAt("hqlog","n")||"0",10)+1; obj.setAt("hqlog","n",String(n)); return String(x); }'
  local POKE5='function invoke(i){ for (var j=0;j<5;j++){ obj.setAt("hq/w","c",String(j)); } return "ok"; }'
  code "[$p] bob deploys hq/{id}:onChange" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$HOOKSRC" "$B/v1/modules?verb=hq/%7Bid%7D:onChange&kind=action&object=allow&lang=text/javascript&$WALL"
  code "[$p] bob deploys bobping:ping (his deploys leave him just under the cap)" 201 -X POST -H "$Bo" -H "$JSH" --data-binary 'function invoke(i){ return "p"; }' "$B/v1/modules?verb=bobping:ping&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] alice deploys poke:go (five writes in one invocation)" 201 -X POST -H "$A" -H "$JSH" --data-binary "$POKE5" "$B/v1/modules?verb=poke:go&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
  code "[$p] alice creates hq/w" 204 -X PUT -H "$A" -H 'Content-Type: application/json' -d '{"c":"x"}' "$B/v1/hq/w"
  code "[$p] control: bob can invoke before any hook has run" 200 -X POST -H "$Bo" --data-binary x "$B/v1/bobping:ping"
  code "[$p] one invocation writes the hooked object five times -> 200" 200 -X POST -H "$A" --data-binary one "$B/v1/poke:go"
  body "[$p] control: the first hook run landed (intercept is live)" '"n":' -H "$Bo" "$B/v1/hqlog"
  body "[$p] once bob is over the cap after the first run, the later runs in the same invocation are refused" '"n":"1"' -H "$Bo" "$B/v1/hqlog"
  rm -rf "$HQ_DATA"
}

say "Hook metering parity: in-process backend"
hook_quota_matrix "hook-inproc"
say "Hook metering parity: process isolation"
hook_quota_matrix "hook-iso" RESTACT_ISOLATION=process
grep -q 'per-request worker process' "$LOG" && ok "[hook-iso] worker isolation enabled" || bad "[hook-iso] isolation not enabled (see $LOG)"

for m in timeout_matrix undeploy_matrix cap_in_invocation_matrix; do
  say "Metering gaps ($m): in-process backend"
  "$m" "${m%_matrix}-inproc"
  say "Metering gaps ($m): process isolation"
  "$m" "${m%_matrix}-iso" RESTACT_ISOLATION=process
  grep -q 'per-request worker process' "$LOG" && ok "[${m%_matrix}-iso] worker isolation enabled" || bad "[${m%_matrix}-iso] isolation not enabled (see $LOG)"
done

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
