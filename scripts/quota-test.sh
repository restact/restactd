#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_seed_default; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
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
run_dir_init quota
LOG="$RUN_DIR/host.log"
PASS=0; FAIL=0; HOST=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { local rc=$?; [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; run_dir_finish "$rc"; }
trap cleanup EXIT

code() { # code <desc> <want> <curl-args...>
  local desc="$1" want="$2"; shift 2
  local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"
  [ "$c" = "$want" ] && ok "$desc (HTTP $c)" || bad "$desc — wanted $want, got $c"
}

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)

say "Build + start host (RESTACT_QUOTA_CALLS=3)"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest component demo || { echo "demo build failed"; exit 2; }
RESTACT_QUOTA_CALLS=3 ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
# MIN-15: fail loudly if the host never came up, rather than running every assertion
# against a dead host (a cascade of unrelated failures that hides the real cause).
curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 || { echo "host did not start (see $LOG)"; cat "$LOG" 2>/dev/null; exit 2; }

say "Anonymous tenant: 3 calls allowed, then fail-closed"
code "call 1 -> 200" 200 -X POST --data-binary 'echo a' "$B/act/demo:run"
code "call 2 -> 200" 200 -X POST --data-binary 'echo b' "$B/act/demo:run"
code "call 3 -> 200" 200 -X POST --data-binary 'echo c' "$B/act/demo:run"
code "call 4 -> 429 (quota)" 429 -X POST --data-binary 'echo d' "$B/act/demo:run"
body4="$(curl -gs -X POST --data-binary 'echo e' "$B/act/demo:run")"
case "$body4" in *'"restact_code":"quota"'*) ok "over-quota body carries restact_code=quota" ;; *) bad "expected quota code, got: $body4" ;; esac

# Data-plane writes are metered too (ADR-0023 / review H-sec3): once the call
# cap is hit, PUT /act/<obj> is refused, bounding an unauthenticated disk-fill.
code "data-plane PUT over quota -> 429" 429 -X PUT -H 'content-type: application/json' -d '{"a":"b"}' "$B/act/qobj/1"
# MOD-D1: a wasm DEPLOY is metered too — an over-quota tenant can't keep deploying
# verbs (denial-of-wallet / disk exhaustion), just like data-plane writes.
code "wasm deploy over quota -> 429" 429 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=qd:op&kind=action&$WALL"

# Route and method are judged before the quota on both backends: an over-quota caller still gets the 404 or
# 405, and the 429 only for a call that would have run.
order_matrix() { # order_matrix <label> [KEY=VAL env...]
  local p="$1"; shift
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  local data; data="$(mktemp -d "${TMPDIR:-/tmp}/restact-quota-order.XXXXXX")"
  env RESTACT_DATA_DIR="$data" RESTACT_QUOTA_CALLS=1 "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "[$p] host failed to start (see $LOG)"; return 1; }
  code "[$p] the one allowed call -> 200" 200 -X POST --data-binary 'echo a' "$B/act/demo:run"
  code "[$p] control: over quota, the right call -> 429" 429 -X POST --data-binary 'echo b' "$B/act/demo:run"
  code "[$p] over quota, an absent route -> 404" 404 -X POST --data-binary x "$B/act/no:such"
  local r; r="$(curl -gs -X POST --data-binary x "$B/act/no:such")"
  case "$r" in *'"restact_code":"verb-not-deployed"'*) ok "[$p] ... with restact_code=verb-not-deployed" ;; *) bad "[$p] absent route: $r" ;; esac
  code "[$p] over quota, the wrong method -> 405" 405 "$B/act/demo:run"
  rm -rf "$data"
}
say "Route and method before quota: in-process, then process isolation"
order_matrix "order-inproc"
order_matrix "order-iso" RESTACT_ISOLATION=process
grep -q 'per-request worker process' "$LOG" && ok "[order-iso] worker isolation enabled" || bad "[order-iso] isolation not enabled (see $LOG)"

# Windowed quota (ADR-0057): with RESTACT_QUOTA_WINDOW_SECS set, a tripped tenant
# recovers once the window elapses (lazy reset — no restart / admin reset needed),
# and the cap re-enforces inside the new window.
say "Windowed quota: RESTACT_QUOTA_CALLS=2 RESTACT_QUOTA_WINDOW_SECS=2"
kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
RESTACT_QUOTA_CALLS=2 RESTACT_QUOTA_WINDOW_SECS=2 ./target/debug/restactd >"$LOG" 2>&1 &
HOST=$!
for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && break; sleep 0.1; done
curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 || { echo "windowed host did not start (see $LOG)"; cat "$LOG" 2>/dev/null; exit 2; }
code "windowed call 1 -> 200" 200 -X POST --data-binary 'echo a' "$B/act/demo:run"
code "windowed call 2 -> 200" 200 -X POST --data-binary 'echo b' "$B/act/demo:run"
code "windowed call 3 -> 429 (tripped)" 429 -X POST --data-binary 'echo c' "$B/act/demo:run"
# ADR-0057 signaling: the windowed 429 names the tripped dimension in its detail
# and carries an honest window-aware Retry-After (≤ the 2s window), not the
# generic advisory 1s stamp.
resp="$(curl -gsi -X POST --data-binary 'echo c2' "$B/act/demo:run")"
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
code "after the window elapses -> 200 (recovered, no restart)" 200 -X POST --data-binary 'echo d' "$B/act/demo:run"
code "second call in the new window -> 200" 200 -X POST --data-binary 'echo e' "$B/act/demo:run"
code "third call in the new window -> 429 (cap re-enforces)" 429 -X POST --data-binary 'echo f' "$B/act/demo:run"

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
  code "[$p] bob deploys hq/{id}:onChange" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$HOOKSRC" "$B/act/modules?verb=hq/%7Bid%7D:onChange&kind=action&object=allow&lang=text/javascript&$WALL"
  code "[$p] bob deploys bobping:ping" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$PINGSRC" "$B/act/modules?verb=bobping:ping&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] alice deploys poke:go" 201 -X POST -H "$A" -H "$JSH" --data-binary "$POKESRC" "$B/act/modules?verb=poke:go&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
  code "[$p] alice creates hq/w" 201 -X PUT -H "$A" -H 'Content-Type: application/json' -d '{"c":"0","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/hq/w"
  code "[$p] control: bob can invoke before any hook has run" 200 -X POST -H "$Bo" --data-binary 'x' "$B/act/bobping:ping"

  code "[$p] alice's verb write fires the hook -> 200" 200 -X POST -H "$A" --data-binary 'one' "$B/act/poke:go"
  body "[$p] control: the hook ran once (intercept is live)" '"n":"1"' -H "$Bo" "$B/act/hqlog"
  code "[$p] the hook's compute was charged to bob: his next invocation is 429" 429 -X POST -H "$Bo" --data-binary 'x' "$B/act/bobping:ping"

  code "[$p] alice's second write -> 200 (the verb itself is alice's, in quota)" 200 -X POST -H "$A" --data-binary 'two' "$B/act/poke:go"
  body "[$p] over-quota registrant: the hook did not run again" '"n":"1"' -H "$Bo" "$B/act/hqlog"
  nbody "[$p] ... and the counter never advanced" '"n":"2"' -H "$Bo" "$B/act/hqlog"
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
  # The fuel ceiling is lifted far above anything 8s of wall clock can burn (the default 100G is
  # ~11s of QuickJS on a fast CPU), so the wall clock, not the instruction budget, ends the spin.
  # A wall stop forfeits up to 120 fuel/ns of its own run time (ADR-0022 item 12): the 8s spinners
  # about 900G, alice's writer frame (hook time left out) a few G at most. The 100G cap sits between.
  # The floor is 7s, not 8s: process isolation stops the wasm 5% (400ms) before the worker timeout.
  hq_start "$p" 100000000000 RESTACT_MAX_VERB_WALL_MS=8000 RESTACT_WORKER_TIMEOUT_MS=8000 RESTACT_MAX_VERB_FUEL=100000000000000 "$@" || return 1
  local TW='wall_ms=8000&fuel=100000000000000'
  local SPIN='function invoke(i){ while(true){} }' PING='function invoke(i){ return "pong"; }'
  local POKE='function invoke(i){ obj.setAt("hq/w","c",String(i)); return "ok"; }'
  code "[$p] bob deploys a hook that spins to its time limit" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$SPIN" "$B/act/modules?verb=hq/%7Bid%7D:onChange&kind=action&object=allow&lang=text/javascript&$TW"
  code "[$p] bob deploys bobping:ping" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$PING" "$B/act/modules?verb=bobping:ping&kind=action&exec=public&lang=text/javascript&$TW"
  code "[$p] alice deploys poke:go" 201 -X POST -H "$A" -H "$JSH" --data-binary "$POKE" "$B/act/modules?verb=poke:go&kind=action&exec=public&object=allow&lang=text/javascript&$TW"
  code "[$p] carol deploys spin:go (her own verb spins to its time limit)" 201 -X POST -H "$Ca" -H "$JSH" --data-binary "$SPIN" "$B/act/modules?verb=spin:go&kind=action&exec=public&lang=text/javascript&$TW"
  code "[$p] carol deploys carolping:ping" 201 -X POST -H "$Ca" -H "$JSH" --data-binary "$PING" "$B/act/modules?verb=carolping:ping&kind=action&exec=public&lang=text/javascript&$TW"
  code "[$p] alice creates hq/w" 201 -X PUT -H "$A" -H 'Content-Type: application/json' -d '{"c":"0","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/hq/w"
  code "[$p] control: bob can invoke" 200 -X POST -H "$Bo" --data-binary x "$B/act/bobping:ping"
  code "[$p] control: carol can invoke" 200 -X POST -H "$Ca" --data-binary x "$B/act/carolping:ping"

  secs "[$p] alice's write fires bob's spinning hook (the hook really ran to its limit)" 7 -X POST -H "$A" --data-binary one "$B/act/poke:go"
  code "[$p] a hook cut off at its time limit is charged to its registrant: bob's next call is 429" 429 -X POST -H "$Bo" --data-binary x "$B/act/bobping:ping"
  code "[$p] ... and alice, who only wrote, is not charged for it" 200 -X POST -H "$A" --data-binary two "$B/act/poke:go"

  secs "[$p] carol invokes her own spinning verb (it really ran to its limit)" 7 -X POST -H "$Ca" --data-binary x "$B/act/spin:go"
  code "[$p] an invocation cut off at its time limit is charged to its caller: carol's next call is 429" 429 -X POST -H "$Ca" --data-binary x "$B/act/carolping:ping"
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
  code "[$p] bob deploys a long-running hook" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$LONG" "$B/act/modules?verb=hq/%7Bid%7D:onChange&kind=action&object=allow&lang=text/javascript&$W"
  code "[$p] bob deploys bobping:ping" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$PING" "$B/act/modules?verb=bobping:ping&kind=action&exec=public&lang=text/javascript&$W"
  code "[$p] alice deploys poke:go" 201 -X POST -H "$A" -H "$JSH" --data-binary "$POKE" "$B/act/modules?verb=poke:go&kind=action&exec=public&object=allow&lang=text/javascript&$W"
  code "[$p] alice creates hq/w" 201 -X PUT -H "$A" -H 'Content-Type: application/json' -d '{"c":"0","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/hq/w"
  code "[$p] control: bob can invoke" 200 -X POST -H "$Bo" --data-binary x "$B/act/bobping:ping"

  local t0 t1; t0=$(mono_s)
  curl -gs -o /dev/null -X POST -H "$A" --data-binary one "$B/act/poke:go" &
  local poke=$!
  sleep 1.5
  code "[$p] bob deletes the hook's code while it is running" 204 -X DELETE -H "$Bo" "$B/act/hq/{id}:onChange/code"
  wait "$poke"; t1=$(mono_s)
  [ $((t1 - t0)) -ge 3 ] && ok "[$p] control: the run outlasted the delete ($((t1 - t0))s)" \
    || bad "[$p] the hook finished in $((t1 - t0))s, before the delete could land mid-run"
  code "[$p] the run is charged to bob although its code was deleted mid-run: his next call is 429" 429 -X POST -H "$Bo" --data-binary x "$B/act/bobping:ping"
  rm -rf "$HQ_DATA"
}

cap_in_invocation_matrix() { # cap_in_invocation_matrix <label> [KEY=VAL env...]
  local p="$1"; shift
  local A="Authorization: Bearer $(mint alice)" Bo="Authorization: Bearer $(mint bob)"
  hq_start "$p" "$HQ_CAP" "$@" || return 1
  local HOOKSRC='function invoke(i){ var x=0; for(var k=0;k<'"${HQ_SPIN:-300000}"';k++){ x=(x+k)%1000003; } var n=parseInt(obj.getAt("hqlog","n")||"0",10)+1; obj.setAt("hqlog","n",String(n)); return String(x); }'
  local POKE5='function invoke(i){ for (var j=0;j<5;j++){ obj.setAt("hq/w","c",String(j)); } return "ok"; }'
  code "[$p] bob deploys hq/{id}:onChange" 201 -X POST -H "$Bo" -H "$JSH" --data-binary "$HOOKSRC" "$B/act/modules?verb=hq/%7Bid%7D:onChange&kind=action&object=allow&lang=text/javascript&$WALL"
  code "[$p] bob deploys bobping:ping (his deploys leave him just under the cap)" 201 -X POST -H "$Bo" -H "$JSH" --data-binary 'function invoke(i){ return "p"; }' "$B/act/modules?verb=bobping:ping&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] alice deploys poke:go (five writes in one invocation)" 201 -X POST -H "$A" -H "$JSH" --data-binary "$POKE5" "$B/act/modules?verb=poke:go&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
  code "[$p] alice creates hq/w" 201 -X PUT -H "$A" -H 'Content-Type: application/json' -d '{"c":"x","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/hq/w"
  code "[$p] control: bob can invoke before any hook has run" 200 -X POST -H "$Bo" --data-binary x "$B/act/bobping:ping"
  code "[$p] one invocation writes the hooked object five times -> 200" 200 -X POST -H "$A" --data-binary one "$B/act/poke:go"
  body "[$p] control: the first hook run landed (intercept is live)" '"n":' -H "$Bo" "$B/act/hqlog"
  body "[$p] once bob is over the cap after the first run, the later runs in the same invocation are refused" '"n":"1"' -H "$Bo" "$B/act/hqlog"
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

# --- Object-count cap (restact#391) ---------------------------------------------------
# RESTACT_QUOTA_OBJECTS=3 caps the objects one owner holds. The creation that would pass it is
# 429 quota (code quota, a detail naming objects, no Retry-After) and stores nothing; an update, and
# a creation after a delete, are not refused; a verb sees the code at the call (in the worker under
# process isolation too); the count survives a restart and is rebuilt when the counts file is
# missing or wrong; a bad value stops the host; unset means no cap.
OBJ_DATA=
obj_start() { # obj_start <label> <cap-or-empty> [KEY=VAL env...]: boots over $OBJ_DATA
  local p="$1" cap="$2"; shift 2
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  local envs=(RESTACT_DATA_DIR="$OBJ_DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_OBJECT_BINDING=implicit)
  # OBJ_OPEN: no authentication, and no seeded object to take a slot of the anonymous count
  if [ -n "${OBJ_OPEN:-}" ]; then envs+=(RESTACT_SEED_DIRS=); else envs+=(RESTACT_JWT_SECRET="$SECRET"); fi
  [ -n "$cap" ] && envs+=(RESTACT_QUOTA_OBJECTS="$cap")
  env -u RESTACT_JWT_SECRET "${envs[@]}" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "[$p] host failed to start (see $LOG)"; return 1; }
}
refused() { # refused <desc> <curl-args...>: 429, code quota, objects in the detail, no Retry-After
  local d="$1"; shift
  local r; r="$(curl -gsi "$@" | tr -d '\r')"
  case "$r" in HTTP/*" 429"*) ok "$d (HTTP 429)" ;; *) bad "$d - wanted 429, got: $(printf '%s' "$r" | head -1)"; return ;; esac
  case "$r" in *'"restact_code":"quota"'*) ok "$d: code quota" ;; *) bad "$d: no quota code in: $(printf '%s' "$r" | tail -1)" ;; esac
  case "$r" in *objects*) ok "$d: the detail names objects" ;; *) bad "$d: detail does not name objects" ;; esac
  printf '%s' "$r" | grep -qi '^retry-after:' && bad "$d: must carry no Retry-After" || ok "$d: no Retry-After"
}

# An anonymous caller's verb on an open host, where one anonymous count covers the verb's creations and
# its hook's: ohk/{id}:run creates its own object with set() and ohk/h/one with setAt(), whose onCreate
# hook creates ohk-x/one.
objects_hook_cells() { # objects_hook_cells <label> <cap> <want-status-of-the-hook's-object> [KEY=VAL env...]
  local p="$1 hook cap=$2" cap="$2" want="$3" J='Content-Type: application/json'; shift 3
  local RUN='function invoke(i){ obj.set("k","v"); obj.setAt("ohk/h/one","k","v"); return "ran"; }'
  local HOOK='function invoke(i){ try { obj.setAt("ohk-x/one","k","v"); } catch(e){} return "ok"; }'
  OBJ_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-quota-objects-open.XXXXXX")"
  OBJ_OPEN=1 obj_start "$p" "$cap" "$@" || { rm -rf "$OBJ_DATA"; return 1; }
  code "[$p] deploy ohk/{id}:run" 201 -X POST -H "$JSH" --data-binary "$RUN" "$B/act/modules?verb=ohk/%7Bid%7D:run&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
  code "[$p] deploy ohk/h/{id}:onCreate" 201 -X POST -H "$JSH" --data-binary "$HOOK" "$B/act/modules?verb=ohk/h/%7Bid%7D:onCreate&kind=action&object=allow&lang=text/javascript&$WALL"
  body "[$p] the anonymous call is admitted" 'ran' -X POST "$B/act/ohk/one:run"
  code "[$p] the caller's object is stored" 200 "$B/act/ohk/one"
  code "[$p] the object that fired the hook is stored" 200 "$B/act/ohk/h/one"
  code "[$p] the hook's object" "$want" "$B/act/ohk-x/one"
  refused "[$p] the anonymous count is at its cap" -X PUT -H "$J" -d '{"k":"v"}' "$B/act/ohk/two"
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=
  rm -rf "$OBJ_DATA"
}

objects_matrix() { # objects_matrix <label> [KEY=VAL env...]
  local p="$1" iso=0; shift
  [ "${1:-}" = "RESTACT_ISOLATION=process" ] && iso=1
  objects_hook_cells "$p" 2 404 "$@"
  objects_hook_cells "$p" 3 200 "$@"
  local A="Authorization: Bearer $(mint alice)" Bo="Authorization: Bearer $(mint bob)" J='Content-Type: application/json'
  OBJ_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-quota-objects.XXXXXX")"
  obj_start "$p" 3 "$@" || { rm -rf "$OBJ_DATA"; return 1; }
  grep -q 'per-request worker process' "$LOG" && [ "${1:-}" = "RESTACT_ISOLATION=process" ] && ok "[$p] worker isolation enabled"

  for i in 1 2 3; do code "[$p] alice creates objs/a$i" 201 -X PUT -H "$A" -H "$J" -d '{"k":"v"}' "$B/act/objs/a$i"; done
  refused "[$p] alice's fourth creation" -X PUT -H "$A" -H "$J" -d '{"k":"v"}' "$B/act/objs/a4"
  code "[$p] the refused creation stored nothing" 404 -H "$A" "$B/act/objs/a4"
  code "[$p] an update at the cap -> 204" 204 -X PUT -H "$A" -H "$J" -d '{"k":"w"}' "$B/act/objs/a1"
  code "[$p] bob has his own count: his creation -> 201" 201 -X PUT -H "$Bo" -H "$J" -d '{"k":"v"}' "$B/act/objs/b1"

  # A verb creating past the cap: the guest sees the code at the call.
  local MK='function invoke(i){ obj.setAt("objs/vmade-" + i,"k","v"); return "ok"; }'
  local TRY='function invoke(i){ try { obj.setAt("objs/vtried-" + i,"k","v"); return "no-error"; } catch(e){ return "caught:" + (String(e && e.message).indexOf("quota") >= 0 ? "quota" : String(e && e.message)); } }'
  code "[$p] alice deploys objmk:go" 201 -X POST -H "$A" -H "$JSH" --data-binary "$MK" "$B/act/modules?verb=objmk:go&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
  code "[$p] alice deploys objtry:go" 201 -X POST -H "$A" -H "$JSH" --data-binary "$TRY" "$B/act/modules?verb=objtry:go&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
  refused "[$p] alice's verb creating at her cap, uncaught" -X POST -H "$A" --data-binary alice "$B/act/objmk:go"
  body "[$p] a verb that catches sees the code quota" 'caught:quota' -X POST -H "$A" --data-binary alice "$B/act/objtry:go"
  code "[$p] nothing the refused verbs wrote is stored" 404 -H "$A" "$B/act/objs/vmade-alice"
  code "[$p] ... nor the catching verb's object" 404 -H "$A" "$B/act/objs/vtried-alice"
  code "[$p] control: bob runs the same verb below his cap -> 200" 200 -X POST -H "$Bo" --data-binary bob "$B/act/objmk:go"
  code "[$p] control: bob's verb creation is stored" 200 -H "$Bo" "$B/act/objs/vmade-bob"

  # A swap beside the bound object's pending creation: the verb creates objsw/<caller> with set(), then
  # objsw-to/<caller> with setAtIf. Each caller starts with its own count.
  local SW='function invoke(i){ obj.set("k","v"); try { obj.setAtIf("objsw-to/" + i,"k","s",undefined); return "swapped"; } catch(e){ return "caught:" + (String(e && e.message).indexOf("quota") >= 0 ? "quota" : String(e && e.message)); } }'
  local UNC='function invoke(i){ obj.set("k","v"); obj.setAtIf("objsw-to/" + i,"k","s",undefined); return "swapped"; }'
  local OWN='function invoke(i){ if (i.indexOf("set-") === 0) obj.set("k","v"); obj.setAtIf(obj.path(),"q","s",undefined); return "swapped"; }'
  local v src
  for v in go unc own; do
    case "$v" in go) src="$SW" ;; unc) src="$UNC" ;; own) src="$OWN" ;; esac
    code "[$p] alice deploys objsw/{id}:$v" 201 -X POST -H "$A" -H "$JSH" --data-binary "$src" "$B/act/modules?verb=objsw/%7Bid%7D:$v&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
  done
  held() { # held <subject> <count>: creates that many objects owned by the subject
    local n; for n in $(seq 1 "$2"); do code "[$p] $1 holds object $n" 201 -X PUT -H "Authorization: Bearer $(mint "$1")" -H "$J" -d '{"k":"v"}' "$B/act/objsw-held/$1-$n"; done
  }
  local Ca="Authorization: Bearer $(mint carol)" Da="Authorization: Bearer $(mint dave)" Er="Authorization: Bearer $(mint erin)"
  local Fr="Authorization: Bearer $(mint frank)" Gr="Authorization: Bearer $(mint grace)"
  held carol 2
  body "[$p] one slot left: a swap creating a second object is refused at the call" 'caught:quota' -X POST -H "$Ca" --data-binary carol "$B/act/objsw/carol:go"
  code "[$p] ... the swap stored nothing" 404 -H "$Ca" "$B/act/objsw-to/carol"
  body "[$p] ... and the bound object is stored" '"k":"v"' -H "$Ca" "$B/act/objsw/carol"
  held grace 2
  refused "[$p] one slot left, the refusal uncaught" -X POST -H "$Gr" --data-binary grace "$B/act/objsw/grace:unc"
  code "[$p] ... the failed call's swap stored nothing" 404 -H "$Gr" "$B/act/objsw-to/grace"
  code "[$p] ... nor its bound object" 404 -H "$Gr" "$B/act/objsw/grace"
  held dave 1
  body "[$p] two slots left: the swap is admitted" 'swapped' -X POST -H "$Da" --data-binary dave "$B/act/objsw/dave:go"
  body "[$p] ... the swap's object is stored" '"k":"s"' -H "$Da" "$B/act/objsw-to/dave"
  body "[$p] ... and the bound object" '"k":"v"' -H "$Da" "$B/act/objsw/dave"
  held erin 2
  body "[$p] one slot left: set then a swap on the bound object is admitted" 'swapped' -X POST -H "$Er" --data-binary set-erin "$B/act/objsw/erin:own"
  body "[$p] ... the swapped member is stored" '"q":"s"' -H "$Er" "$B/act/objsw/erin"
  body "[$p] ... and the set one" '"k":"v"' -H "$Er" "$B/act/objsw/erin"
  held frank 2
  body "[$p] one slot left: a swap alone creates the bound object" 'swapped' -X POST -H "$Fr" --data-binary swap-frank "$B/act/objsw/frank:own"
  body "[$p] ... which is stored" '"q":"s"' -H "$Fr" "$B/act/objsw/frank"

  # A composed child's creation beside its caller's pending one: objco/<caller>:go creates its own object
  # with set(), then calls objco-kid:mk, which creates objco-to/<caller>.
  local KID='function invoke(i){ try { obj.setAt("objco-to/" + i,"k","v"); return "made"; } catch(e){ return "caught:" + (String(e && e.message).indexOf("quota") >= 0 ? "quota" : String(e && e.message)); } }'
  local PAR='function invoke(i){ obj.set("k","v"); return compose("objco-kid:mk", i); }'
  code "[$p] alice deploys objco-kid:mk" 201 -X POST -H "$A" -H "$JSH" --data-binary "$KID" "$B/act/modules?verb=objco-kid:mk&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
  code "[$p] alice deploys objco/{id}:go" 201 -X POST -H "$A" -H "$JSH" --data-binary "$PAR" "$B/act/modules?verb=objco/%7Bid%7D:go&kind=action&exec=public&object=allow&calls=objco-kid:mk&lang=text/javascript&$WALL"
  local He="Authorization: Bearer $(mint heidi)" Iv="Authorization: Bearer $(mint ivan)"
  held heidi 2
  body "[$p] one slot left: a composed creation beside the caller's is refused at the call" 'caught:quota' -X POST -H "$He" --data-binary heidi "$B/act/objco/heidi:go"
  code "[$p] ... it stored nothing" 404 -H "$He" "$B/act/objco-to/heidi"
  body "[$p] ... and the caller's object is stored" '"k":"v"' -H "$He" "$B/act/objco/heidi"
  held ivan 1
  body "[$p] two slots left: the composed creation is admitted" 'made' -X POST -H "$Iv" --data-binary ivan "$B/act/objco/ivan:go"
  body "[$p] ... and stored" '"k":"v"' -H "$Iv" "$B/act/objco-to/ivan"
  body "[$p] ... beside the caller's object" '"k":"v"' -H "$Iv" "$B/act/objco/ivan"

  code "[$p] alice deletes objs/a1" 204 -X DELETE -H "$A" "$B/act/objs/a1"
  code "[$p] a creation after the delete -> 201" 201 -X PUT -H "$A" -H "$J" -d '{"k":"v"}' "$B/act/objs/a4"

  # Restart/counts-file/unset/bad-value boots are parent-side store checks; run them once in-process.
  if [ "$iso" = 1 ]; then
    kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=
    rm -rf "$OBJ_DATA"
    return 0
  fi

  # Restart on the same data directory: still at the cap.
  obj_start "$p" 3 "$@" || { rm -rf "$OBJ_DATA"; return 1; }
  refused "[$p] after a restart alice is still at the cap" -X PUT -H "$A" -H "$J" -d '{"k":"v"}' "$B/act/objs/a5"
  # The counts file is rebuilt at boot when it is missing or wrong.
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  [ -f "$OBJ_DATA/store/object-counts.json" ] && ok "[$p] control: the host keeps a counts file" || bad "[$p] no object-counts.json in the data directory"
  rm -f "$OBJ_DATA/store/object-counts.json"
  obj_start "$p" 3 "$@" || { rm -rf "$OBJ_DATA"; return 1; }
  refused "[$p] with the counts file deleted, still at the cap" -X PUT -H "$A" -H "$J" -d '{"k":"v"}' "$B/act/objs/a5"
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  printf '{"alice":{"n":0,"bytes":0},"bob":{"n":0,"bytes":0}}' > "$OBJ_DATA/store/object-counts.json"
  obj_start "$p" 3 "$@" || { rm -rf "$OBJ_DATA"; return 1; }
  refused "[$p] with wrong counts on disk, still at the cap" -X PUT -H "$A" -H "$J" -d '{"k":"v"}' "$B/act/objs/a5"

  # The counts are kept with no cap; a cap set at the next start binds at once.
  obj_start "$p" "" "$@" || { rm -rf "$OBJ_DATA"; return 1; }
  code "[$p] with the variable unset, alice's fourth object -> 201" 201 -X PUT -H "$A" -H "$J" -d '{"k":"v"}' "$B/act/objs/a5"
  code "[$p] ... and a fifth" 201 -X PUT -H "$A" -H "$J" -d '{"k":"v"}' "$B/act/objs/a6"
  obj_start "$p" 5 "$@" || { rm -rf "$OBJ_DATA"; return 1; }
  refused "[$p] cap set to the count the unset run reached: the next creation is refused" -X PUT -H "$A" -H "$J" -d '{"k":"v"}' "$B/act/objs/a7"

  # A bad value stops the host before it serves.
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  RESTACT_DATA_DIR="$OBJ_DATA" RESTACT_QUOTA_OBJECTS=abc ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  if ! test_host_wait_exit "$HOST" 60 curl -sf -m 2 "$B/healthz"; then bad "[$p] RESTACT_QUOTA_OBJECTS=abc must stop the host: $(test_host_not_refused "$LOG")"
  elif [ "$TEST_HOST_EXIT" = 0 ]; then bad "[$p] RESTACT_QUOTA_OBJECTS=abc exited 0"
  else ok "[$p] RESTACT_QUOTA_OBJECTS=abc stops the host (exit $TEST_HOST_EXIT)"; fi
  grep -q 'RESTACT_QUOTA_OBJECTS' "$LOG" && ok "[$p] and names the variable" || bad "[$p] the refusal does not name RESTACT_QUOTA_OBJECTS"
  HOST=
  rm -rf "$OBJ_DATA"
}

say "Object-count cap: in-process backend"
objects_matrix "objects-inproc"
say "Object-count cap: process isolation"
objects_matrix "objects-iso" RESTACT_ISOLATION=process
grep -q 'per-request worker process' "$LOG" || true

# --- Per-owner storage residency cap (restact#183, ADR-0152) -------------------------------
# RESTACT_QUOTA_STORAGE_BYTES=100 caps the blob bytes one OWNER holds now: an overwrite of a held
# object fits, a second object past the cap is 429 quota (a detail naming storage, no Retry-After),
# a delete frees the bytes, the holdings survive a restart (and a wrong counts file), 0 is a real
# cap, `off` is unset, and a bad value stops the host. A verb's write runs in the worker under
# process isolation: that leg proves the parent handed the worker the resolved cap (a worker with
# no cap, or the wrong one, fails the cells), and the in-invocation refusal proves the per-tree ledger.
OP=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
build_guest component obj-probe || { echo "obj-probe build failed"; exit 2; }
SIXTY_FILE="$(mktemp "${TMPDIR:-/tmp}/restact-quota-60.XXXXXX")"
head -c 60 /dev/zero | tr '\0' 'a' > "$SIXTY_FILE"
sq_refused() { # sq_refused <desc> <curl-args...>: 429, code quota, storage in the detail, no Retry-After
  local d="$1"; shift
  local r; r="$(curl -gsi "$@" | tr -d '\r')"
  case "$r" in HTTP/*" 429"*) ok "$d (HTTP 429)" ;; *) bad "$d - wanted 429, got: $(printf '%s' "$r" | head -1)"; return ;; esac
  case "$r" in *'"restact_code":"quota"'*) ok "$d: code quota" ;; *) bad "$d: no quota code in: $(printf '%s' "$r" | tail -1)" ;; esac
  case "$r" in *storage*) ok "$d: the detail names storage" ;; *) bad "$d: detail does not name storage" ;; esac
  printf '%s' "$r" | grep -qi '^retry-after:' && bad "$d: must carry no Retry-After" || ok "$d: no Retry-After"
}
sq_junk() { # sq_junk <value>: the host refuses to start and names the variable
  local val="$1"
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  RESTACT_DATA_DIR="$OBJ_DATA" RESTACT_QUOTA_STORAGE_BYTES="$val" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  if ! test_host_wait_exit "$HOST" 60 curl -sf -m 2 "$B/healthz"; then bad "RESTACT_QUOTA_STORAGE_BYTES=$val must stop the host: $(test_host_not_refused "$LOG")"
  elif [ "$TEST_HOST_EXIT" = 0 ]; then bad "RESTACT_QUOTA_STORAGE_BYTES=$val exited 0"
  else ok "RESTACT_QUOTA_STORAGE_BYTES=$val stops the host (exit $TEST_HOST_EXIT)"; fi
  grep -q 'RESTACT_QUOTA_STORAGE_BYTES' "$LOG" && ok "... and names the variable" || bad "the refusal does not name RESTACT_QUOTA_STORAGE_BYTES"
  HOST=
}

storage_matrix() { # storage_matrix <label> [KEY=VAL env...]
  local p="$1" iso=0; shift
  [ "${1:-}" = "RESTACT_ISOLATION=process" ] && iso=1
  local A="Authorization: Bearer $(mint alice)" Bo="Authorization: Bearer $(mint bob)"
  local Ca="Authorization: Bearer $(mint carol)" D="Authorization: Bearer $(mint dave)"
  local J='Content-Type: application/json' O='Content-Type: application/octet-stream'
  local sixty; sixty="$(cat "$SIXTY_FILE")"
  OBJ_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-quota-storage.XXXXXX")"
  obj_start "$p" "" RESTACT_QUOTA_STORAGE_BYTES=100 "$@" || { rm -rf "$OBJ_DATA"; return 1; }
  if [ "${1:-}" = "RESTACT_ISOLATION=process" ]; then
    grep -q 'per-request worker process' "$LOG" && ok "[$p] worker isolation enabled" || bad "[$p] isolation not enabled (see $LOG)"
  fi

  code "[$p] alice stores 60 bytes at st/a" 201 -X PUT -H "$A" -H "$O" --data-binary @"$SIXTY_FILE" "$B/act/st/a"
  code "[$p] overwriting the object she holds fits" 204 -X PUT -H "$A" -H "$O" --data-binary @"$SIXTY_FILE" "$B/act/st/a"
  sq_refused "[$p] a second 60-byte object of alice's" -X PUT -H "$A" -H "$O" --data-binary @"$SIXTY_FILE" "$B/act/st/b"
  code "[$p] the refused object stored nothing" 404 -H "$A" "$B/act/st/b"
  code "[$p] bob is metered on his own holdings: 60 bytes -> 201" 201 -X PUT -H "$Bo" -H "$O" --data-binary @"$SIXTY_FILE" "$B/act/st/c"
  code "[$p] alice deletes st/a" 204 -X DELETE -H "$A" "$B/act/st/a"
  code "[$p] the delete freed the bytes: st/b -> 201" 201 -X PUT -H "$A" -H "$O" --data-binary @"$SIXTY_FILE" "$B/act/st/b"

  # Restart/counts-file checks are parent-side store logic; run them once in-process.
  if [ "$iso" = 0 ]; then
    # Restart on the same data directory: the holdings are still counted, even over a wrong counts file.
    obj_start "$p" "" RESTACT_QUOTA_STORAGE_BYTES=100 "$@" || { rm -rf "$OBJ_DATA"; return 1; }
    sq_refused "[$p] after a restart alice still holds 60 bytes" -X PUT -H "$A" -H "$O" --data-binary @"$SIXTY_FILE" "$B/act/st/d"
    kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
    printf '{"alice":{"n":0,"bytes":0},"bob":{"n":0,"bytes":0}}' > "$OBJ_DATA/store/object-counts.json"
    obj_start "$p" "" RESTACT_QUOTA_STORAGE_BYTES=100 "$@" || { rm -rf "$OBJ_DATA"; return 1; }
    sq_refused "[$p] with wrong counts on disk, still held" -X PUT -H "$A" -H "$O" --data-binary @"$SIXTY_FILE" "$B/act/st/d"
  fi

  # Verb tier. The write runs in the worker under isolation, which has only the cap the parent handed it:
  # no cap would admit the second object, a wrong one would refuse the first.
  code "[$p] carol creates st/v" 201 -X PUT -H "$Ca" -H "$J" -d '{"k":"v"}' "$B/act/st/v"
  code "[$p] carol creates st/w" 201 -X PUT -H "$Ca" -H "$J" -d '{"k":"v"}' "$B/act/st/w"
  code "[$p] carol deploys st/v:probe" 201 -X POST -H "$Ca" -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=st/v:probe&kind=action&exec=public&$WALL"
  body "[$p] a verb's 60 bytes under the cap are stored" 'ok' -X POST -H "$Ca" --data-binary "setbytes text/plain $sixty" "$B/act/st/v:probe"
  body "[$p] ... and read back" "text=$sixty" -X POST -H "$Ca" --data-binary 'bytestext' "$B/act/st/v:probe"
  sq_refused "[$p] a verb's second object past carol's cap" -X POST -H "$Ca" --data-binary "setbytesat st/w text/plain $sixty" "$B/act/st/v:probe"
  nbody "[$p] ... the refused verb write stored nothing" "$sixty" -H "$Ca" "$B/act/st/w"
  body "[$p] ... st/w still holds its JSON" '"k":"v"' -H "$Ca" "$B/act/st/w"
  # One invocation: bound setbytes 60 then 60 (the first is staged, so the second is refused at the call).
  code "[$p] dave creates st/t" 201 -X PUT -H "$D" -H "$J" -d '{"k":"v"}' "$B/act/st/t"
  code "[$p] dave deploys st/t:probe" 201 -X POST -H "$D" -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=st/t:probe&kind=action&exec=public&$WALL"
  local mr; mr="$(curl -gs -X POST -H "$D" --data-binary $'multi\nsetbytes text/plain '"$sixty"$'\nsetbytes text/plain '"$sixty" "$B/act/st/t:probe")"
  case "$mr" in *ok*ERR:quota*) ok "[$p] one invocation: the first 60 passes, the second is refused quota";; *) bad "[$p] in-invocation refusal: got '${mr:0:200}'";; esac

  # 0/off/junk config checks run at parent boot; run them once in-process.
  if [ "$iso" = 0 ]; then
    # 0 is a real cap, `off` is unset, a bad value stops the host.
    obj_start "$p" "" RESTACT_QUOTA_STORAGE_BYTES=0 "$@" || { rm -rf "$OBJ_DATA"; return 1; }
    sq_refused "[$p] a cap of 0 refuses a 60-byte blob" -X PUT -H "$Bo" -H "$O" --data-binary @"$SIXTY_FILE" "$B/act/st/z"
    obj_start "$p" "" RESTACT_QUOTA_STORAGE_BYTES=off "$@" || { rm -rf "$OBJ_DATA"; return 1; }
    code "[$p] RESTACT_QUOTA_STORAGE_BYTES=off is unset: no cap" 201 -X PUT -H "$A" -H "$O" --data-binary @"$SIXTY_FILE" "$B/act/st/z"
    sq_junk 10GB
    sq_junk -5
  else
    kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=
  fi
  rm -rf "$OBJ_DATA"
}

say "Storage residency cap: in-process backend"
storage_matrix "storage-inproc"
say "Storage residency cap: process isolation"
storage_matrix "storage-iso" RESTACT_ISOLATION=process
rm -f "$SIXTY_FILE"

# --- WASI host calls end at the verb's wall limit (restact#976) ---------------------------
# A verb parked in a WASI import (sleep(Duration::MAX) = subscribe-duration + a blocking poll) is
# out of reach of fuel and epoch interruption. It must end at the verb's own wall limit with the
# wall-limit status (504 timeout), well before the worker kill (RESTACT_WORKER_TIMEOUT_MS, left
# at 60 s here, so the kill cannot satisfy the cell), and must not hold the host's single wasm
# in-flight permit (RESTACT_MAX_WASM_INFLIGHT=1): the next call runs.
CLOCK=examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm
build_guest sdk clock-probe-sdk || { echo "clock-probe-sdk build failed"; exit 2; }
under() { # under <desc> <max-seconds> <curl-args...>: the call answered within that many seconds
  local d="$1" max="$2"; shift 2
  local t; t="$(curl -gs -m 30 -o /dev/null -w '%{time_total}' "$@")"
  awk -v t="$t" -v m="$max" 'BEGIN{exit !(t+0<m+0)}' && ok "$d (${t}s)" || bad "$d - wanted < ${max}s, took ${t}s"
}
wasi_wall_matrix() { # wasi_wall_matrix <label> [KEY=VAL env...]
  local p="$1"; shift
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  local data; data="$(mktemp -d "${TMPDIR:-/tmp}/restact-wasi-wall.XXXXXX")"
  env RESTACT_DATA_DIR="$data" RESTACT_MAX_WASM_INFLIGHT=1 RESTACT_WORKER_TIMEOUT_MS=60000 "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "[$p] host failed to start (see $LOG)"; return 1; }
  code "[$p] deploy the probe with a 1500 ms wall limit" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$CLOCK" "$B/act/modules?verb=wl:probe&kind=action&wall_ms=1500"
  body "[$p] control: a short sleep under the limit still answers" "slept:50" -X POST --data-binary 'sleep:50' "$B/act/wl:probe"
  for mode in sleep:max poll:never; do
    code "[$p] $mode -> 504 (the wall-limit status)" 504 -m 30 -X POST --data-binary "$mode" "$B/act/wl:probe"
    under "[$p] $mode ended near the wall limit, not at the worker kill" 8 -X POST --data-binary "$mode" "$B/act/wl:probe"
    body "[$p] the next call runs (the in-flight permit was released)" "slept:10" -m 10 -X POST --data-binary 'sleep:10' "$B/act/wl:probe"
  done
  # SIGKILL: a host with a verb still parked in a WASI call (the regression) ignores a graceful stop.
  kill -9 "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  HOST=
  rm -rf "$data"
}

say "WASI sleeps end at the wall limit: in-process backend"
wasi_wall_matrix "wasi-wall-inproc"
say "WASI sleeps end at the wall limit: process isolation"
wasi_wall_matrix "wasi-wall-iso" RESTACT_ISOLATION=process

# --- Per-principal in-flight wasm cap (restact#1026) -------------------------------------
# One principal cannot hold every RESTACT_MAX_WASM_INFLIGHT permit. A sleeper (clock-probe
# `sleep:<ms>`, no fuel burned) holds its slot for a known wall time. With a global cap of 4,
# a per-principal cap of 2 and an anonymous cap of 3 under HS256:
#   - alice's 4 parallel sleepers: 2 run, 2 are refused 429 quota (Retry-After: 1) at once;
#   - meanwhile bob's call answers promptly (the issue's own test);
#   - anonymous callers (a public sleeper) get their OWN cap, 3, not the per-principal 2;
#   - a junk value of either variable stops the host, naming it.
# A refusal that never fires would let the 2 extra sleepers run, so each cell asserts the 429s.
pi_start() { # pi_start <label> <KEY=VAL env...>
  local p="$1"; shift
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  PI_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-pi-cap.XXXXXX")"
  env RESTACT_DATA_DIR="$PI_DATA" RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_WORKER_TIMEOUT_MS=60000 "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "[$p] host failed to start (see $LOG)"; rm -rf "$PI_DATA"; return 1; }
}
pi_fire() { # pi_fire <outdir> <n> <token|-> <ms>: n parallel sleepers; one "<code> <secs>" file each
  local out="$1" n="$2" tok="$3" ms="$4" i
  PI_PIDS=()
  for i in $(seq 1 "$n"); do
    ( if [ "$tok" = - ]; then
        curl -gs -m 30 -o "$out/$i.body" -D "$out/$i.hdr" -w '%{http_code} %{time_total}' -X POST --data-binary "sleep:$ms" "$B/act/pi:sleep" >"$out/$i.res"
      else
        curl -gs -m 30 -o "$out/$i.body" -D "$out/$i.hdr" -w '%{http_code} %{time_total}' -H "Authorization: Bearer $tok" -X POST --data-binary "sleep:$ms" "$B/act/pi:sleep" >"$out/$i.res"
      fi ) &
    PI_PIDS+=($!)
  done
}
pi_count() { # pi_count <outdir> <http-code> <max-secs|-> : files with that code (and, if given, answered within max-secs)
  local f c t n=0
  for f in "$1"/*.res; do
    read -r c t <"$f"
    [ "$c" = "$2" ] || continue
    if [ "$3" != - ]; then awk -v t="$t" -v m="$3" 'BEGIN{exit !(t+0<m+0)}' || continue; fi
    n=$((n+1))
  done
  echo "$n"
}
pi_matrix() { # pi_matrix <label> [KEY=VAL env...]
  local p="$1"; shift
  pi_start "$p" RESTACT_MAX_WASM_INFLIGHT=4 RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL=2 RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS=3 "$@" || return 1
  local A; A="$(mint alice)"; local Bo; Bo="$(mint bob)"
  code "[$p] alice deploys the public sleeper (wall_ms=10000)" 201 -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/wasm' --data-binary @"$CLOCK" "$B/act/modules?verb=pi:sleep&kind=action&exec=public&wall_ms=10000"

  local out; out="$(mktemp -d "${TMPDIR:-/tmp}/restact-pi-out.XXXXXX")"
  pi_fire "$out" 4 "$A" 5000
  sleep 1
  # bob, while alice holds her two slots and has two refusals: prompt, successful.
  local bt
  bt="$(curl -gs -m 10 -o "$out/bob.body" -w '%{http_code} %{time_total}' -H "Authorization: Bearer $Bo" -X POST --data-binary 'sleep:10' "$B/act/pi:sleep")"
  wait "${PI_PIDS[@]}"
  [ "$(pi_count "$out" 200 -)" = 2 ] && ok "[$p] alice: exactly 2 of 4 parallel sleepers ran (200)" || bad "[$p] alice: wanted 2 x 200, got $(pi_count "$out" 200 -); results: $(cat "$out"/*.res | tr '\n' ' ')"
  [ "$(pi_count "$out" 429 1)" = 2 ] && ok "[$p] alice: the other 2 were refused 429 in under 1 s" || bad "[$p] alice: wanted 2 x 429 under 1 s, got $(pi_count "$out" 429 1); results: $(cat "$out"/*.res | tr '\n' ' ')"
  grep -il '"restact_code":"quota"' "$out"/*.body >/dev/null 2>&1 && ok "[$p] the refusals carry restact_code=quota" || bad "[$p] no refusal carried restact_code=quota"
  grep -il '^retry-after: 1' "$out"/*.hdr >/dev/null 2>&1 && ok "[$p] ... and Retry-After: 1" || bad "[$p] no refusal carried Retry-After: 1"
  case "$bt" in "200 "*) ok "[$p] bob answered 200 while alice was at her cap (${bt#* }s)";; *) bad "[$p] bob wanted 200, got '$bt'";; esac
  awk -v t="${bt#* }" 'BEGIN{exit !(t+0<2.5)}' && ok "[$p] ... in under 2.5 s" || bad "[$p] bob took ${bt#* }s"
  grep -q 'slept:10' "$out/bob.body" && ok "[$p] ... with slept:10" || bad "[$p] bob's body: $(cat "$out/bob.body")"
  code "[$p] alice is served again once her sleepers finished" 200 -m 10 -H "Authorization: Bearer $A" -X POST --data-binary 'sleep:10' "$B/act/pi:sleep"
  rm -rf "$out"

  # Anonymous callers share their OWN bucket (3), not the per-principal cap (2).
  out="$(mktemp -d "${TMPDIR:-/tmp}/restact-pi-out.XXXXXX")"
  pi_fire "$out" 5 - 2500
  wait "${PI_PIDS[@]}"
  [ "$(pi_count "$out" 200 -)" = 3 ] && ok "[$p] anonymous: exactly 3 of 5 parallel sleepers ran (the anonymous cap)" || bad "[$p] anonymous: wanted 3 x 200, got $(pi_count "$out" 200 -); results: $(cat "$out"/*.res | tr '\n' ' ')"
  [ "$(pi_count "$out" 429 1)" = 2 ] && ok "[$p] anonymous: the other 2 were refused 429 in under 1 s" || bad "[$p] anonymous: wanted 2 x 429 under 1 s, got $(pi_count "$out" 429 1)"
  rm -rf "$out"

  # Object reads are charged to the same buckets: a held anonymous share refuses an
  # anonymous GET/HEAD at once, and alice's full cap refuses her next GET; bob and alice-vs-anonymous
  # are untouched. The holders are sleepers, so the share is full for a known time.
  curl -gsf -o /dev/null -X PUT -H "Authorization: Bearer $A" -H 'Content-Type: application/json' --data-binary '{"a":1,"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/pi-read/obj" && ok "[$p] alice seeds an object to read" || bad "[$p] seeding the object failed"
  out="$(mktemp -d "${TMPDIR:-/tmp}/restact-pi-out.XXXXXX")"
  pi_fire "$out" 3 - 3000
  sleep 1
  local g
  g="$(curl -gs -m 5 -o "$out/rd.body" -D "$out/rd.hdr" -w '%{http_code} %{time_total}' "$B/act/pi-read/obj")"
  case "$g" in "429 "*) ok "[$p] anonymous GET past the share -> 429 (${g#* }s)";; *) bad "[$p] anonymous GET past the share: wanted 429, got '$g'";; esac
  grep -q '"restact_code":"quota"' "$out/rd.body" && ok "[$p] ... carrying restact_code=quota" || bad "[$p] anonymous GET refusal body: $(cat "$out/rd.body")"
  g="$(curl -gs -m 5 -I -o /dev/null -w '%{http_code}' "$B/act/pi-read/obj")"
  [ "$g" = 429 ] && ok "[$p] anonymous HEAD past the share -> 429" || bad "[$p] anonymous HEAD past the share: wanted 429, got '$g'"
  g="$(curl -gs -m 5 -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $A" "$B/act/pi-read/obj")"
  [ "$g" = 200 ] && ok "[$p] an authenticated GET is not charged to the anonymous share" || bad "[$p] authenticated GET while the share is full: wanted 200, got '$g'"
  wait "${PI_PIDS[@]}"
  code "[$p] an anonymous GET is served again once the share is free" 200 -m 5 "$B/act/pi-read/obj"
  rm -rf "$out"

  out="$(mktemp -d "${TMPDIR:-/tmp}/restact-pi-out.XXXXXX")"
  pi_fire "$out" 2 "$A" 3000
  sleep 1
  g="$(curl -gs -m 5 -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $A" "$B/act/pi-read/obj")"
  [ "$g" = 429 ] && ok "[$p] alice's GET at her per-principal cap -> 429" || bad "[$p] alice's GET at her cap: wanted 429, got '$g'"
  g="$(curl -gs -m 5 -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $Bo" "$B/act/pi-read/obj")"
  [ "$g" = 200 ] && ok "[$p] bob's GET is unaffected" || bad "[$p] bob's GET: wanted 200, got '$g'"
  wait "${PI_PIDS[@]}"
  rm -rf "$out"
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  HOST=
  rm -rf "$PI_DATA"
}
pi_junk() { # pi_junk <var> <value>: the host refuses to start and names the variable
  local var="$1" val="$2"
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  local data; data="$(mktemp -d "${TMPDIR:-/tmp}/restact-pi-junk.XXXXXX")"
  env RESTACT_DATA_DIR="$data" RESTACT_JWT_SECRET="$SECRET" "$var=$val" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  if ! test_host_wait_exit "$HOST" 60 curl -sf -m 2 "$B/healthz"; then bad "$var=$val must stop the host: $(test_host_not_refused "$LOG")"
  elif [ "$TEST_HOST_EXIT" = 0 ]; then bad "$var=$val exited 0"
  else ok "$var=$val stops the host (exit $TEST_HOST_EXIT)"; fi
  grep -q "$var" "$LOG" && ok "... and names $var" || bad "the refusal does not name $var"
  HOST=
  rm -rf "$data"
}

say "Per-principal in-flight cap: in-process backend"
pi_matrix "pi-inproc"
say "Per-principal in-flight cap: process isolation"
pi_matrix "pi-iso" RESTACT_ISOLATION=process
say "Per-principal in-flight cap: junk values refuse boot"
pi_junk RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL junk
pi_junk RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS junk

# --- Shares of the open event streams (ADR-0144) -------------------------------------------
# A node with 4 stream places, 2 per account and 1 for anonymous callers under HS256: alice's third stream and
# the second anonymous one are 429 quota while bob still subscribes, a full node is 503, both with Retry-After: 1,
# and closing a stream frees its place.
sse_open() { # sse_open <dir> <name> <token|-> <uri>: hold a stream open in the background; fails unless it opened
  local out="$1" n="$2" tok="$3" uri="$4" auth=()
  [ "$tok" = - ] || auth=(-H "Authorization: Bearer $tok")
  curl -gsN -m 120 -o /dev/null -D "$out/$n.hdr" -H 'Accept: text/event-stream' ${auth[@]+"${auth[@]}"} "$B$uri" &
  SSE_PID=$!
  SSE_PIDS+=("$SSE_PID")
  for _ in $(seq 1 100); do [ -s "$out/$n.hdr" ] && break; sleep 0.1; done
  grep -q '^HTTP/1.1 200' "$out/$n.hdr"
}
sse_refused() { # sse_refused <dir> <desc> <want> <restact_code> <token|-> <uri>
  local out="$1" desc="$2" want="$3" rc="$4" tok="$5" uri="$6" c auth=()
  [ "$tok" = - ] || auth=(-H "Authorization: Bearer $tok")
  c="$(curl -gs -m 3 -o "$out/r.body" -D "$out/r.hdr" -w '%{http_code}' -H 'Accept: text/event-stream' ${auth[@]+"${auth[@]}"} "$B$uri")"
  [ "$c" = "$want" ] && grep -q "\"restact_code\":\"$rc\"" "$out/r.body" && ok "$desc -> $want $rc" || bad "$desc: wanted $want $rc, got $c $(head -c 300 "$out/r.body")"
  grep -qi '^retry-after: 1' "$out/r.hdr" && ok "... with Retry-After: 1" || bad "$desc: no Retry-After: 1"
}
sse_share_matrix() { # sse_share_matrix <label> [KEY=VAL env...]
  local p="$1"; shift
  pi_start "$p" RESTACT_MAX_SSE_STREAMS=4 RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL=2 RESTACT_MAX_SSE_STREAMS_ANONYMOUS=1 "$@" || return 1
  local A Bo out first c
  A="$(mint alice)"; Bo="$(mint bob)"
  out="$(mktemp -d "${TMPDIR:-/tmp}/restact-sse-share.XXXXXX")"
  SSE_PIDS=()
  grep -q 'event stream shares: per principal 2, anonymous .* 1$' "$LOG" && ok "[$p] the start line names both shares" || bad "[$p] no start line with the shares"
  curl -gsf -o /dev/null -X PUT -H "Authorization: Bearer $A" -H 'Content-Type: application/json' --data-binary '{"a":1,"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/sse-share/obj" && ok "[$p] alice seeds an object" || bad "[$p] seeding the object failed"
  sse_open "$out" a1 "$A" /act/sse-share/obj && ok "[$p] alice opens a stream" || bad "[$p] alice's first stream"
  first="$SSE_PID"
  sse_open "$out" a2 "$A" /act/@host/checkpoint && ok "[$p] alice opens a second one, on a host topic" || bad "[$p] alice's second stream"
  sse_refused "$out" "[$p] alice's third stream" 429 quota "$A" "/act/sse-share/obj?scope=subtree"
  sse_open "$out" n1 - /act/sse-share/obj && ok "[$p] an anonymous stream opens" || bad "[$p] the anonymous stream"
  sse_refused "$out" "[$p] a second anonymous stream" 429 quota - /act/sse-share/obj
  sse_open "$out" b1 "$Bo" /act/sse-share/obj && ok "[$p] bob subscribes while alice is at her share" || bad "[$p] bob's stream"
  sse_refused "$out" "[$p] bob's second stream on the full node" 503 unavailable "$Bo" /act/sse-share/obj
  kill "$first" 2>/dev/null; wait "$first" 2>/dev/null
  c=
  for _ in $(seq 1 50); do
    c="$(curl -gs -m 1 -o /dev/null -w '%{http_code}' -H 'Accept: text/event-stream' -H "Authorization: Bearer $A" "$B/act/sse-share/obj")"
    [ "$c" = 200 ] && break
    sleep 0.1
  done
  [ "$c" = 200 ] && ok "[$p] closing a stream frees alice's place" || bad "[$p] alice after closing a stream: wanted 200, got '$c'"
  kill "${SSE_PIDS[@]}" 2>/dev/null; wait "${SSE_PIDS[@]}" 2>/dev/null
  rm -rf "$out"
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  HOST=
  rm -rf "$PI_DATA"
}
say "Event stream shares: in-process backend"
sse_share_matrix "sse-inproc"
say "Event stream shares: process isolation"
sse_share_matrix "sse-iso" RESTACT_ISOLATION=process
say "Event stream limits: junk values refuse boot"
pi_junk RESTACT_MAX_SSE_STREAMS off
pi_junk RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL junk
pi_junk RESTACT_MAX_SSE_STREAMS_ANONYMOUS junk

# --- Idempotency-Key claim outlives a dropped request (restactd#1306) ----------------------
# A client that times out while its keyed verb still runs and retries at once must be refused
# 409, not start a second run; once the run ends the key replays the first result. Keys are
# honoured only for an authenticated caller, so this runs under HS256. Each cell asserts the 409,
# so a claim that was released on disconnect cannot pass as a vacuous no-op.
idem_matrix() { # idem_matrix <label> [KEY=VAL env...]
  local p="$1"; shift
  pi_start "$p" "$@" || return 1
  local A; A="$(mint alice)"
  code "[$p] alice deploys the public sleeper" 201 -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/wasm' --data-binary @"$CLOCK" "$B/act/modules?verb=ik:sleep&kind=action&exec=public&wall_ms=10000"
  curl -gs -o /dev/null -m 0.4 -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: ik-drop' --data-binary 'sleep:2000' "$B/act/ik:sleep"
  code "[$p] an immediate retry while the dropped run still executes -> 409" 409 -m 5 -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: ik-drop' --data-binary 'sleep:10' "$B/act/ik:sleep"
  local i c=409 g=
  for i in $(seq 1 100); do
    g="$(curl -gs -m 5 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: ik-drop' --data-binary 'sleep:10' "$B/act/ik:sleep")"
    c="${g##*$'\n'}"
    [ "$c" != 409 ] && break
    sleep 0.1
  done
  if [ "$c" = 200 ]; then ok "[$p] once the run ended the key settled (HTTP 200)"; else bad "[$p] the key never settled: HTTP $c"; fi
  # A fresh run would answer slept:10; only a replay of the dropped run says slept:2000.
  case "${g%$'\n'*}" in slept:2000) ok "[$p] the retry replayed the first run's result" ;; *) bad "[$p] wanted a replay of slept:2000, got '${g%$'\n'*}'" ;; esac
  # The header is capped at 255 bytes and a longer key is refused before any idempotency work:
  # 400 invalid-input naming the header, no claim (a repeat is 400 again, never 409) and no run
  # (a 1.5 s sleeper answers at once). The 255-byte key is the positive control for every refusal.
  local k255 k256 kmb255 kmb256 g2 t
  k255="$(printf 'k%.0s' $(seq 1 255))"; k256="${k255}k"
  kmb256="$(printf '\303\251%.0s' $(seq 1 128))"; kmb255="$(printf '\303\251%.0s' $(seq 1 127))k"
  g2="$(curl -gs -m 5 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H "Idempotency-Key: $k255" --data-binary 'sleep:10' "$B/act/ik:sleep")"
  case "$g2" in "slept:10"$'\n'200) ok "[$p] a 255-byte key is accepted and runs" ;; *) bad "[$p] a 255-byte key: '$g2'" ;; esac
  g2="$(curl -gs -m 5 -w '\n%{http_code} %{time_total}' -X POST -H "Authorization: Bearer $A" -H "Idempotency-Key: $k256" --data-binary 'sleep:1500' "$B/act/ik:sleep")"
  t="${g2##*$'\n'}"
  case "$t" in 400\ *) ok "[$p] a 256-byte key -> 400" ;; *) bad "[$p] a 256-byte key: wanted 400, got '$t'" ;; esac
  case "$g2" in *invalid-input*) ok "[$p] the refusal is invalid-input" ;; *) bad "[$p] refusal is not invalid-input: '$g2'" ;; esac
  case "$g2" in *[Ii]dempotency-[Kk]ey*) ok "[$p] the refusal names the header" ;; *) bad "[$p] refusal does not name the header: '$g2'" ;; esac
  awk -v t="${t#* }" 'BEGIN{exit !(t<1.0)}' && ok "[$p] the refused request did not run the verb" || bad "[$p] the refused request took ${t#* }s, so the verb ran"
  code "[$p] a repeat of the refused key is 400 again, not 409 (no claim was left)" 400 -m 5 -X POST -H "Authorization: Bearer $A" -H "Idempotency-Key: $k256" --data-binary 'sleep:10' "$B/act/ik:sleep"
  code "[$p] a 256-byte multibyte key (128 two-byte characters) -> 400" 400 -m 5 -X POST -H "Authorization: Bearer $A" -H "Idempotency-Key: $kmb256" --data-binary 'sleep:10' "$B/act/ik:sleep"
  code "[$p] a multibyte key is refused for its characters, whatever its length" 400 -m 5 -X POST -H "Authorization: Bearer $A" -H "Idempotency-Key: $kmb255" --data-binary 'sleep:10' "$B/act/ik:sleep"
  # The cap holds in async mode too: 400, no operation created, no run; the 255-byte key is accepted (202).
  g2="$(curl -gs -m 5 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $A" -H 'Prefer: respond-async' -H "Idempotency-Key: $k256" --data-binary 'sleep:10' "$B/act/ik:sleep")"
  case "$g2" in *invalid-input*$'\n'400) ok "[$p] a 256-byte key with respond-async -> 400 invalid-input" ;; *) bad "[$p] 256-byte key with respond-async: '$g2'" ;; esac
  g2="$(curl -gs -m 5 -H "Authorization: Bearer $A" "$B/operations")"
  case "$g2" in *operations/*) bad "[$p] the refused async request created an operation: '$g2'" ;; *) ok "[$p] the refused async request created no operation" ;; esac
  # A different 255-byte key: k255 is already settled by the synchronous run above, so it would replay that.
  code "[$p] a 255-byte key with respond-async -> 202" 202 -m 5 -X POST -H "Authorization: Bearer $A" -H 'Prefer: respond-async' -H "Idempotency-Key: j${k255#k}" --data-binary 'sleep:10' "$B/act/ik:sleep"
  g2="$(curl -gs -m 5 -H "Authorization: Bearer $A" "$B/operations")"
  n="$(printf '%s' "$g2" | grep -oE '"name": ?"operations/' | wc -l)"
  [ "$n" -eq 1 ] && ok "[$p] the listing shows exactly the control's operation" || bad "[$p] expected exactly one operation, got $n: '$g2'"
  # A key that is not visible ASCII is not a valid Structured Field String: refused 400 invalid-input
  # naming the header, never dropped (a dropped key would let the retry run the verb twice). The
  # sleeper would take 1.5 s, so a fast 400 also proves no run; a repeat is 400 again (no claim).
  local knu kob
  knu=$'caf\303\251-1'; kob=$'k\351y-1'
  for kk in "$knu" "$kob"; do
    g2="$(curl -gs -m 5 -w '\n%{http_code} %{time_total}' -X POST -H "Authorization: Bearer $A" -H "Idempotency-Key: $kk" --data-binary 'sleep:1500' "$B/act/ik:sleep")"
    t="${g2##*$'\n'}"
    case "$t" in 400\ *) ok "[$p] a non-ASCII key -> 400" ;; *) bad "[$p] a non-ASCII key: wanted 400, got '$t'" ;; esac
    case "$g2" in *invalid-input*) ok "[$p] the non-ASCII refusal is invalid-input" ;; *) bad "[$p] non-ASCII refusal is not invalid-input: '$g2'" ;; esac
    case "$g2" in *[Ii]dempotency-[Kk]ey*) ok "[$p] the non-ASCII refusal names the header" ;; *) bad "[$p] non-ASCII refusal does not name the header: '$g2'" ;; esac
    awk -v t="${t#* }" 'BEGIN{exit !(t<1.0)}' && ok "[$p] the non-ASCII request did not run the verb" || bad "[$p] the non-ASCII request took ${t#* }s, so the verb ran"
    code "[$p] a repeat of the non-ASCII key is 400 again (no claim left)" 400 -m 5 -X POST -H "Authorization: Bearer $A" -H "Idempotency-Key: $kk" --data-binary 'sleep:10' "$B/act/ik:sleep"
  done
  code "[$p] a repeated Idempotency-Key field -> 400" 400 -m 5 -X POST -H "Authorization: Bearer $A" -H 'Idempotency-Key: dup-1' -H 'Idempotency-Key: dup-2' --data-binary 'sleep:10' "$B/act/ik:sleep"
  code "[$p] a repeated Idempotency-Key field with respond-async -> 400" 400 -m 5 -X POST -H "Authorization: Bearer $A" -H 'Prefer: respond-async' -H 'Idempotency-Key: dup-1' -H 'Idempotency-Key: dup-1' --data-binary 'sleep:10' "$B/act/ik:sleep"
  code "[$p] a non-ASCII key with respond-async -> 400" 400 -m 5 -X POST -H "Authorization: Bearer $A" -H 'Prefer: respond-async' -H "Idempotency-Key: $knu" --data-binary 'sleep:10' "$B/act/ik:sleep"
  g2="$(curl -gs -m 5 -H "Authorization: Bearer $A" "$B/operations")"
  n="$(printf '%s' "$g2" | grep -oE '"name": ?"operations/' | wc -l)"
  [ "$n" -eq 1 ] && ok "[$p] the refused non-ASCII async request created no operation" || bad "[$p] expected still one operation, got $n: '$g2'"
  # A respond-async repeat with the same key replays the original 202 (same Location and body) and
  # starts no second operation; another route or another caller with the key is a different key.
  # Each replay cell compares against the first response, so a host that starts a second operation
  # cannot pass.
  local Bk r1 r2 l1 l2 l3 l4 b1 b2 lr
  Bk="$(mint bob)"
  code "[$p] alice deploys a second sleeper route" 201 -X POST -H "Authorization: Bearer $A" -H 'Content-Type: application/wasm' --data-binary @"$CLOCK" "$B/act/modules?verb=ik:sleep2&kind=action&exec=public&wall_ms=10000"
  r1="$(curl -gsi -m 5 -X POST -H "Authorization: Bearer $A" -H 'Prefer: respond-async' -H 'Idempotency-Key: ak-1' --data-binary 'sleep:600' "$B/act/ik:sleep" | tr -d '\r')"
  case "$r1" in HTTP/*" 202"*) ok "[$p] the keyed async POST -> 202" ;; *) bad "[$p] the keyed async POST: '$(printf '%s' "$r1" | head -1)'" ;; esac
  l1="$(printf '%s' "$r1" | sed -n 's/^[Ll]ocation: *//p')"; b1="$(printf '%s' "$r1" | tail -1)"
  [ -n "$l1" ] && ok "[$p] the 202 carries a Location" || bad "[$p] the 202 has no Location"
  r2="$(curl -gsi -m 5 -X POST -H "Authorization: Bearer $A" -H 'Prefer: respond-async' -H 'Idempotency-Key: ak-1' --data-binary 'sleep:600' "$B/act/ik:sleep" | tr -d '\r')"
  case "$r2" in HTTP/*" 202"*) ok "[$p] the keyed async repeat -> 202" ;; *) bad "[$p] the keyed async repeat: '$(printf '%s' "$r2" | head -1)'" ;; esac
  l2="$(printf '%s' "$r2" | sed -n 's/^[Ll]ocation: *//p')"; b2="$(printf '%s' "$r2" | tail -1)"
  [ "$l1" = "$l2" ] && ok "[$p] the repeat names the original operation" || bad "[$p] repeat Location '$l2' differs from '$l1'"
  [ "$b1" = "$b2" ] && ok "[$p] the repeat body is the original body" || bad "[$p] repeat body '$b2' differs from '$b1'"
  l3="$(curl -gsi -m 5 -X POST -H "Authorization: Bearer $A" -H 'Prefer: respond-async' -H 'Idempotency-Key: ak-1' --data-binary 'sleep:10' "$B/act/ik:sleep2" | tr -d '\r' | sed -n 's/^[Ll]ocation: *//p')"
  [ -n "$l3" ] && [ "$l3" != "$l1" ] && ok "[$p] the same key on another route is another operation" || bad "[$p] another route: Location '$l3' (first '$l1')"
  l4="$(curl -gsi -m 5 -X POST -H "Authorization: Bearer $Bk" -H 'Prefer: respond-async' -H 'Idempotency-Key: ak-1' --data-binary 'sleep:10' "$B/act/ik:sleep" | tr -d '\r' | sed -n 's/^[Ll]ocation: *//p')"
  [ -n "$l4" ] && [ "$l4" != "$l1" ] && ok "[$p] the same key for another caller is another operation" || bad "[$p] another caller: Location '$l4' (first '$l1')"
  settled=
  for i in $(seq 1 50); do
    g2="$(curl -gs -m 5 -H "Authorization: Bearer $A" "$B$l1")"
    case "$g2" in *'"done": true'*|*'"done":true'*) settled=1; break ;; esac
    sleep 0.1
  done
  [ -n "$settled" ] && ok "[$p] the first operation settled" || bad "[$p] the first operation never settled: '$g2'"
  r2="$(curl -gsi -m 5 -X POST -H "Authorization: Bearer $A" -H 'Prefer: respond-async' -H 'Idempotency-Key: ak-1' --data-binary 'sleep:10' "$B/act/ik:sleep" | tr -d '\r')"
  case "$r2" in HTTP/*" 202"*) ok "[$p] a repeat after the operation settled -> 202" ;; *) bad "[$p] settled repeat: '$(printf '%s' "$r2" | head -1)'" ;; esac
  [ "$(printf '%s' "$r2" | sed -n 's/^[Ll]ocation: *//p')" = "$l1" ] && ok "[$p] the settled repeat still names the original operation" || bad "[$p] settled repeat Location differs from '$l1'"
  g2="$(curl -gs -m 5 -H "Authorization: Bearer $A" "$B/operations")"
  n="$(printf '%s' "$g2" | grep -oE '"name": ?"operations/' | wc -l)"
  [ "$n" -eq 3 ] && ok "[$p] alice has exactly three operations (control, ak-1 on two routes)" || bad "[$p] expected three operations, got $n: '$g2'"
  # Concurrent repeats: one operation (a loser replays the 202 or is refused 409 while the claim is pending).
  # The subshell waits on its own pids: a bare wait there also waits on the parent's $HOST under bash 5.3 (#1992).
  lr="$(pids=(); for i in 1 2 3 4 5 6; do curl -gsi -m 5 -X POST -H "Authorization: Bearer $A" -H 'Prefer: respond-async' -H 'Idempotency-Key: ak-race' --data-binary 'sleep:300' "$B/act/ik:sleep" | tr -d '\r' & pids+=($!); done; wait "${pids[@]}")"
  n="$(printf '%s' "$lr" | sed -n 's/^[Ll]ocation: *//p' | sort -u | wc -l)"
  [ "$n" -eq 1 ] && ok "[$p] six concurrent keyed async POSTs name one operation" || bad "[$p] concurrent repeats named $n operations: '$lr'"
  sleep 0.5
  g2="$(curl -gs -m 5 -H "Authorization: Bearer $A" "$B/operations")"
  n="$(printf '%s' "$g2" | grep -oE '"name": ?"operations/' | wc -l)"
  [ "$n" -eq 4 ] && ok "[$p] the race added exactly one operation" || bad "[$p] expected four operations after the race, got $n: '$g2'"
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  HOST=
  rm -rf "$PI_DATA"
}
say "Idempotency-Key claim of a dropped request: in-process backend"
idem_matrix "idem-inproc"
say "Idempotency-Key claim of a dropped request: process isolation"
idem_matrix "idem-iso" RESTACT_ISOLATION=process

# --- Per-owner deployed-verb cap (restactd#988) -------------------------------------------
# RESTACT_QUOTA_VERBS=2 caps the verbs one owner has deployed. A deploy that CREATES a route past
# the cap is 429 quota (a detail naming verbs, no Retry-After) and stores nothing; a replace, a
# rollback, a policy write and a delete are never refused; bob has his own count; a junk value
# stops the host and names the variable. Deploys run in the parent, so both backends are proven.
# Every refusal cell also asserts the route stayed absent (404), so a refusal that never fires
# cannot pass as a vacuous no-op.
vq_refused() { # vq_refused <desc> <curl-args...>: 429, code quota, verbs in the detail, no Retry-After
  local d="$1"; shift
  local r; r="$(curl -gsi "$@" | tr -d '\r')"
  case "$r" in HTTP/*" 429"*) ok "$d (HTTP 429)" ;; *) bad "$d - wanted 429, got: $(printf '%s' "$r" | head -1)"; return ;; esac
  case "$r" in *'"restact_code":"quota"'*) ok "$d: code quota" ;; *) bad "$d: no quota code in: $(printf '%s' "$r" | tail -1)" ;; esac
  case "$r" in *verb*) ok "$d: the detail names verbs" ;; *) bad "$d: detail does not name verbs" ;; esac
  printf '%s' "$r" | grep -qi '^retry-after:' && bad "$d: must carry no Retry-After" || ok "$d: no Retry-After"
}

verbs_matrix() { # verbs_matrix <label> [KEY=VAL env...]
  local p="$1"; shift
  local A="Authorization: Bearer $(mint alice)" Bo="Authorization: Bearer $(mint bob)" JSJ='Content-Type: text/javascript'
  local SRC1='function invoke(i){ return "one"; }' SRC2='function invoke(i){ return "two"; }'
  local M='exec=public&lang=text/javascript'
  VQ_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-quota-verbs.XXXXXX")"
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  env RESTACT_DATA_DIR="$VQ_DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_QUOTA_VERBS=2 "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "[$p] host failed to start (see $LOG)"; rm -rf "$VQ_DATA"; return 1; }
  grep -q 'per-request worker process' "$LOG" && [ "${1:-}" = "RESTACT_ISOLATION=process" ] && ok "[$p] worker isolation enabled"

  code "[$p] alice deploys vq:a1 (script)" 201 -X POST -H "$A" -H "$JSJ" --data-binary "$SRC1" "$B/act/modules?verb=vq:a1&kind=action&$M&$WALL"
  code "[$p] alice deploys vq:a2 (wasm)" 201 -X POST -H "$A" -H 'Content-Type: application/wasm' --data-binary "@$DEMO" "$B/act/modules?verb=vq:a2&kind=action&exec=public"
  vq_refused "[$p] alice's third create (script)" -X POST -H "$A" -H "$JSJ" --data-binary "$SRC1" "$B/act/modules?verb=vq:a3&kind=action&$M&$WALL"
  code "[$p] the refused create stored nothing" 404 -H "$A" "$B/act/vq:a3/code"
  vq_refused "[$p] alice's third create (wasm)" -X POST -H "$A" -H 'Content-Type: application/wasm' --data-binary "@$DEMO" "$B/act/modules?verb=vq:a4&kind=action&exec=public"
  code "[$p] ... nor the wasm one" 404 -H "$A" "$B/act/vq:a4/code"
  vq_refused "[$p] a create-only deploy at the cap" -X POST -H "$A" -H "$JSJ" -H 'If-None-Match: *' --data-binary "$SRC1" "$B/act/modules?verb=vq:a5&kind=action&$M&$WALL"

  code "[$p] a redeploy of an existing route at the cap -> 201" 201 -X POST -H "$A" -H "$JSJ" --data-binary "$SRC2" "$B/act/modules?verb=vq:a1&kind=action&$M&$WALL"
  code "[$p] PUT :verb/code replace at the cap -> 204" 204 -X PUT -H "$A" -H "$JSJ" --data-binary "$SRC1" "$B/act/vq:a1/code"
  local pol; pol="$(curl -gs -H "$A" "$B/act/vq:a1/policy")"
  code "[$p] a policy write at the cap -> 204" 204 -X PUT -H "$A" -H 'Content-Type: application/json' -d "$pol" "$B/act/vq:a1/policy"
  code "[$p] control: the replaced verb answers" 200 -X POST -H "$A" --data-binary x "$B/act/vq:a1"

  code "[$p] bob has his own count: first create -> 201" 201 -X POST -H "$Bo" -H "$JSJ" --data-binary "$SRC1" "$B/act/modules?verb=vq:b1&kind=action&$M&$WALL"
  code "[$p] bob's second create -> 201" 201 -X POST -H "$Bo" -H "$JSJ" --data-binary "$SRC1" "$B/act/modules?verb=vq:b2&kind=action&$M&$WALL"
  vq_refused "[$p] bob's third create" -X POST -H "$Bo" -H "$JSJ" --data-binary "$SRC1" "$B/act/modules?verb=vq:b3&kind=action&$M&$WALL"

  code "[$p] alice deletes vq:a1" 204 -X DELETE -H "$A" "$B/act/vq:a1/code"
  code "[$p] a create after the delete -> 201" 201 -X POST -H "$A" -H "$JSJ" --data-binary "$SRC1" "$B/act/modules?verb=vq:a3&kind=action&$M&$WALL"
  vq_refused "[$p] and back at the cap" -X POST -H "$A" -H "$JSJ" --data-binary "$SRC1" "$B/act/modules?verb=vq:a6&kind=action&$M&$WALL"

  # The count is rebuilt from the stored records: still at the cap after a restart.
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  env RESTACT_DATA_DIR="$VQ_DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_QUOTA_VERBS=2 "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  vq_refused "[$p] after a restart alice is still at the cap" -X POST -H "$A" -H "$JSJ" --data-binary "$SRC1" "$B/act/modules?verb=vq:a7&kind=action&$M&$WALL"
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  HOST=
  rm -rf "$VQ_DATA"
}

say "Per-owner verb cap: in-process backend"
verbs_matrix "verbs-inproc"
say "Per-owner verb cap: process isolation"
verbs_matrix "verbs-iso" RESTACT_ISOLATION=process
say "Per-owner verb cap: junk values refuse boot"
pi_junk RESTACT_QUOTA_VERBS junk
pi_junk RESTACT_QUOTA_VERBS -1
pi_junk RESTACT_QUOTA_VERBS 10k

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
