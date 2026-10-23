#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Schedules + topic subscriptions as registered resources (ADR-0045 — the
# ADR-0014 remainder): a schedule binds an interval to a target action, a
# subscription binds an event topic to one; each firing runs through the normal
# invoke path under REGISTRANT authority and is billed to the registrant.
#
# Starts its own host over a durable store (floor lowered to 1s for the test)
# and asserts:
#   (1) discovery advertises `schedules` + `verb-subscriptions`;
#   (2) registration validation (function target / unresolvable / below-floor);
#   (3) a 1s schedule FIRES (the target's object data advances) and lastFiredAt
#       is persisted;
#   (4) a restart over the same data dir RESUMES the schedule with at most one
#       catch-up firing (never a burst of missed intervals);
#   (5) a subscription fires on a host auto-published data-plane event;
#   (6) DELETE stops firing;
#   (7) RESTACT_DISABLE_SCHEDULES omits the token + refuses registration (501);
#   (8) with HS256 auth: anonymous registration -> 401 (M3) and the collections
#       are owner-scoped; and
#   (9) the firing matrix again under process isolation (ADR-0019) for
#       executor-backend parity; and
#  (10) ADR-0110: verb subscriptions are read-gated -- registration on an
#       unreadable or absent topic is 404, delivery stops on a revocation and
#       resumes on a re-grant, and RESTACT_DISABLE_EVENTS withdraws both tokens.
#  (11) restact#609: once DELETE answers 204 the schedule never fires again.
#       N schedules are each deleted at a random point in their firing cycle
#       (some land inside a sweep); after a settle none is listed, none is in
#       the store (a restart does not bring one back) and the target's counter
#       stops moving. Probabilistic by nature; on a main without the fix it is
#       red on nearly every run at N=12.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 408 a deploy-and-call (restact#342)
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; LOG="${TMPDIR:-/tmp}/restact-schedule.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody(){ local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — must NOT contain *$w*, got '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; }
trap cleanup EXIT

# start_host [extra KEY=VAL env...] — fresh data dir.
start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-schedule.XXXXXX")"
  start_host_same "$@"
}
# start_host_same [env...] — restart over the CURRENT data dir (persistence).
start_host_same() {
  stop_host
  # ADR-0113: an authenticated host defaults to strict; this script's fixtures deploy onto absent objects, so pin implicit (measured: 409 on every deploy otherwise)
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 "$@" \
      ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

# The target action: counts firings in its bound object (`npc`).
TICK='function invoke(i){ var n = Number(obj.get("count")||"0")+1; obj.set("count", String(n)); return String(n); }'
PEEK='function invoke(i){ return "f"; }'
deploy_targets() {
  local p="$1"
  code "[$p] deploy npc:tick (action)" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$TICK" "$B/v1/modules?verb=npc:tick&kind=action&lang=text/javascript&$WALL"
  code "[$p] deploy npc:peek (function)" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$PEEK" "$B/v1/modules?verb=npc:peek&kind=function&lang=text/javascript&$WALL"
}

# The current firing count on `npc` (0 when the object doesn't exist yet).
count() { curl -gs "$B/v1/npc" | sed -n 's/.*"count":"\([0-9]*\)".*/\1/p'; }
count_or_zero() { local c; c="$(count)"; echo "${c:-0}"; }

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
[ -f "$JS_RUNNER" ] || { echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0; }

# ---------------------------------------------------------------------------
say "Schedules: registration validation + live firing (in-process backend)"
start_host || exit 1
deploy_targets "inproc"
body "discovery advertises schedules"          '"schedules"'          "$B/.well-known/restact"
body "discovery advertises verb-subscriptions" '"verb-subscriptions"' "$B/.well-known/restact"
# ADR-0110: the read gate is REQUIRED alongside verb-subscriptions.
body "discovery advertises verb-subscriptions-read-gate" '"verb-subscriptions-read-gate"' "$B/.well-known/restact"

code "register: unresolvable target -> 400" 400 -X POST -H "$JA" \
  -d '{"target":"no:such","intervalSeconds":1}' "$B/v1/schedules"
code "register: function target -> 400" 400 -X POST -H "$JA" \
  -d '{"target":"npc:peek","intervalSeconds":1}' "$B/v1/schedules"
code "register: below the interval floor -> 400" 400 -X POST -H "$JA" \
  -d '{"target":"npc:tick","intervalSeconds":0}' "$B/v1/schedules"

REG="$(curl -gs -X POST -H "$JA" -d '{"target":"npc:tick","intervalSeconds":1}' "$B/v1/schedules")"
SID="$(printf '%s' "$REG" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
case "$REG" in *'"intervalSeconds":1'*) ok "schedule registered ($SID)";; *) bad "registration failed: $REG";; esac
body "schedule listed in the collection" "$SID" "$B/v1/schedules"

# Wait for the 1s schedule to fire TWICE, polling to a generous ceiling rather
# than sleeping a fixed 2.6s. The fixed sleep left no margin at all: the second
# firing had to land within 2.6s of registration INCLUDING a QuickJS worker
# spawn per firing, so one slow tick on a loaded runner reds the leg. Observed
# on main (run 34372581678): `count=1` while `lastFiredAt` was already
# persisted — i.e. it HAD fired, just once inside the window. The ceiling is
# 20x the interval; the failure message reports what was actually observed.
FIRE_TICKS=0
FIRE_CEIL=200          # x0.1s = 20s = 20 intervals at the 1s test floor
while :; do
  C1="$(count_or_zero)"
  [ "$C1" -ge 2 ] && break
  [ "$FIRE_TICKS" -ge "$FIRE_CEIL" ] && break
  sleep 0.1; FIRE_TICKS=$((FIRE_TICKS+1))
done
FIRE_S="$((FIRE_TICKS/10)).$((FIRE_TICKS%10))"
if [ "$C1" -ge 2 ]; then
  ok "the 1s schedule fired (count=$C1 after ~${FIRE_S}s)"
else
  bad "schedule did not fire twice within 20s (count=$C1 after ~${FIRE_S}s)"
fi
body "lastFiredAt persisted on the record" '"lastFiredAt"' "$B/v1/schedules/$SID"

# ---------------------------------------------------------------------------
say "Restart over the same data dir: resume, never burst"
# Re-read the baseline immediately before the stop: the schedule keeps firing
# through the assertion above, and a stale C1 inflates the resume GAIN below by
# every firing that happened in between.
C1="$(count_or_zero)"
stop_host
sleep 4   # downtime worth ~4 missed 1s intervals
start_host_same || exit 1
body "registration survived the restart" "$SID" "$B/v1/schedules"
sleep 1.6
C2="$(count_or_zero)"
GAIN=$(( C2 - C1 ))
# ~4s of downtime + ~1.6s live: a burst would replay the missed intervals (gain
# >= 5); the catch-up rule allows at most one immediate firing + the live ones.
if [ "$GAIN" -ge 1 ] && [ "$GAIN" -le 3 ]; then
  ok "schedule resumed without a burst (gain=$GAIN after 4s downtime)"
else
  bad "expected a burst-free resume gain of 1..3, got $GAIN (C1=$C1, C2=$C2)"
fi

# ---------------------------------------------------------------------------
say "Subscriptions: a host auto-published data-plane event fires the target"
code "delete the schedule -> 204" 204 -X DELETE "$B/v1/schedules/$SID"
sleep 2.2
C3="$(count_or_zero)"; sleep 1.3; C4="$(count_or_zero)"
[ "$C3" = "$C4" ] && ok "deleted schedule is inert (count stable at $C3)" || bad "deleted schedule still fired ($C3 -> $C4)"

# ADR-0110: a subscription binds an EXISTING, readable topic object, so the
# topic is created first and the firing is its next write (an onChange).
code "PUT widget/7 (creates the topic object)" 204 -X PUT -H "$JA" -d '{"color":"red"}' "$B/v1/widget/7"
C4="$(count_or_zero)"
SUBREG="$(curl -gs -X POST -H "$JA" -d '{"topic":"widget/7","target":"npc:tick"}' "$B/v1/subscriptions")"
SUBID="$(printf '%s' "$SUBREG" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[ -n "$SUBID" ] && ok "subscription registered ($SUBID)" || bad "subscription registration failed: $SUBREG"
code "PUT widget/7 (auto-publishes onChange)" 204 -X PUT -H "$JA" -d '{"color":"teal"}' "$B/v1/widget/7"
sleep 1.0
C5="$(count_or_zero)"
[ "$C5" -gt "$C4" ] && ok "subscription fired on the published event ($C4 -> $C5)" || bad "subscription did not fire ($C4 -> $C5)"
code "delete the subscription -> 204" 204 -X DELETE "$B/v1/subscriptions/$SUBID"

# ---------------------------------------------------------------------------
say "Kill switch: RESTACT_DISABLE_SCHEDULES"
start_host RESTACT_DISABLE_SCHEDULES=1 || exit 1
deploy_targets "killswitch"
nbody "discovery omits the schedules token" '"schedules"' "$B/.well-known/restact"
code "registration refused -> 501" 501 -X POST -H "$JA" \
  -d '{"target":"npc:tick","intervalSeconds":1}' "$B/v1/schedules"

# ---------------------------------------------------------------------------
say "Kill switch: RESTACT_DISABLE_EVENTS withdraws BOTH subscription tokens (ADR-0110 D6)"
start_host RESTACT_DISABLE_EVENTS=1 || exit 1
nbody "events off: discovery omits verb-subscriptions" '"verb-subscriptions"' "$B/.well-known/restact"
nbody "events off: discovery omits verb-subscriptions-read-gate" '"verb-subscriptions-read-gate"' "$B/.well-known/restact"

# ---------------------------------------------------------------------------
say "Auth (M3 + owner scoping)"
if command -v openssl >/dev/null 2>&1; then
  SECRET="test-secret-padding-to-32-bytes-or-more"
  b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
  mint() {
    local sub="$1" exp h p sig
    exp=$(( $(date +%s) + 3600 ))
    h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
    p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
    sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
    printf '%s.%s.%s' "$h" "$p" "$sig"
  }
  ALICE="$(mint alice)"; BOB="$(mint bob)"
  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1
  code "deploy npc:tick (alice)" 201 -X POST -H 'Content-Type: text/javascript' \
    -H "Authorization: Bearer $ALICE" --data-binary "$TICK" \
    "$B/v1/modules?verb=npc:tick&kind=action&lang=text/javascript&$WALL"
  code "anonymous registration under auth -> 401" 401 -X POST -H "$JA" \
    -d '{"target":"npc:tick","intervalSeconds":1}' "$B/v1/schedules"
  AREG="$(curl -gs -X POST -H "$JA" -H "Authorization: Bearer $ALICE" \
    -d '{"target":"npc:tick","intervalSeconds":1}' "$B/v1/schedules")"
  ASID="$(printf '%s' "$AREG" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
  [ -n "$ASID" ] && ok "alice registered ($ASID)" || bad "alice registration failed: $AREG"
  nbody "bob's listing omits alice's schedule" "$ASID" -H "Authorization: Bearer $BOB" "$B/v1/schedules"
  code  "bob GET by id -> 404 (owner-scoped)" 404 -H "Authorization: Bearer $BOB" "$B/v1/schedules/$ASID"
  code  "bob DELETE -> 404 (owner-scoped)" 404 -X DELETE -H "Authorization: Bearer $BOB" "$B/v1/schedules/$ASID"

  # ADR-0110: verb subscriptions are read-gated at registration and at every
  # delivery. bob's target is his OWN action (bound to `bnpc`), so his firings
  # are observable on an object he owns.
  AH="Authorization: Bearer $ALICE"; BH="Authorization: Bearer $BOB"
  bcount() { curl -gs -H "$BH" "$B/v1/bnpc" | sed -n 's/.*"count":"\([0-9]*\)".*/\1/p'; }
  bcount0() { local c; c="$(bcount)"; echo "${c:-0}"; }
  code "deploy bnpc:tick (bob)" 201 -X POST -H 'Content-Type: text/javascript' -H "$BH" \
    --data-binary "$TICK" "$B/v1/modules?verb=bnpc:tick&kind=action&lang=text/javascript&$WALL"
  code "alice PUT secret/1 (read: owner only)" 204 -X PUT -H "$JA" -H "$AH" \
    -d '{"s":"v","$policy":{"read":["owner"]}}' "$B/v1/secret/1"
  code "bob registering on alice's unreadable object -> 404" 404 -X POST -H "$JA" -H "$BH" \
    -d '{"topic":"secret/1","target":"bnpc:tick"}' "$B/v1/subscriptions"
  code "bob registering on an absent topic -> 404 (identical refusal)" 404 -X POST -H "$JA" -H "$BH" \
    -d '{"topic":"secret/never","target":"bnpc:tick"}' "$B/v1/subscriptions"
  code "alice PUT shared/1 (read: owner + bob)" 204 -X PUT -H "$JA" -H "$AH" \
    -d '{"v":"0","$policy":{"read":["owner","sub:bob"]}}' "$B/v1/shared/1"
  GREG="$(curl -gs -X POST -H "$JA" -H "$BH" -d '{"topic":"shared/1","target":"bnpc:tick"}' "$B/v1/subscriptions")"
  case "$GREG" in *'"owner":"bob"'*) ok "bob registered on the topic he can read";; *) bad "bob's readable registration failed: $GREG";; esac
  code "alice PUT shared/1 (v1, still readable)" 204 -X PUT -H "$JA" -H "$AH" \
    -d '{"v":"1","$policy":{"read":["owner","sub:bob"]}}' "$B/v1/shared/1"
  G1=0; for _ in $(seq 1 50); do G1="$(bcount0)"; [ "$G1" -ge 1 ] && break; sleep 0.1; done
  [ "$G1" -ge 1 ] && ok "granted: the subscription fires (count=$G1)" || bad "granted: the subscription did not fire (count=$G1)"
  sleep 1.3   # beyond the default 1000ms min gap
  code "alice revokes bob's read (this write is the probe event)" 204 -X PUT -H "$JA" -H "$AH" \
    -d '{"v":"2","$policy":{"read":["owner"]}}' "$B/v1/shared/1"
  sleep 2.5
  G2="$(bcount0)"
  [ "$G2" = "$G1" ] && ok "revoked: no delivery (count stable at $G2)" || bad "revoked: a delivery fired after the revocation ($G1 -> $G2)"
  code "alice re-grants bob's read" 204 -X PUT -H "$JA" -H "$AH" \
    -d '{"v":"3","$policy":{"read":["owner","sub:bob"]}}' "$B/v1/shared/1"
  G3="$G2"; for _ in $(seq 1 50); do G3="$(bcount0)"; [ "$G3" -gt "$G2" ] && break; sleep 0.1; done
  [ "$G3" -gt "$G2" ] && ok "re-granted: deliveries resume ($G2 -> $G3)" || bad "re-granted: no delivery after the re-grant ($G2 -> $G3)"
else
  echo "  (skip) auth section — openssl unavailable"
fi

# ---------------------------------------------------------------------------
say "Process isolation (ADR-0019): the firing path runs in a worker"
start_host RESTACT_ISOLATION=process || exit 1
deploy_targets "isolation"
IREG="$(curl -gs -X POST -H "$JA" -d '{"target":"npc:tick","intervalSeconds":1}' "$B/v1/schedules")"
ISID="$(printf '%s' "$IREG" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[ -n "$ISID" ] && ok "schedule registered under isolation ($ISID)" || bad "registration failed: $IREG"
# Each isolation firing spawns a worker subprocess (~1s+ cold under load), and
# the sweep serializes firings — poll up to ~12s for two firings rather than
# assuming the 1s cadence holds wall-clock (flake-proofing).
CI=0
for _ in $(seq 1 24); do CI="$(count_or_zero)"; [ "$CI" -ge 2 ] && break; sleep 0.5; done
[ "$CI" -ge 2 ] && ok "schedule fires through the worker backend (count=$CI)" || bad "no firing under isolation (count=$CI)"
# ADR-0110: create the topic object before subscribing (see widget/7 above).
code "PUT widget/9 (creates the topic object)" 204 -X PUT -H "$JA" -d '{"x":"0"}' "$B/v1/widget/9"
SUBI="$(curl -gs -X POST -H "$JA" -d '{"topic":"widget/9","target":"npc:tick"}' "$B/v1/subscriptions")"
SIDI="$(printf '%s' "$SUBI" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
# Stop the schedule first so the count delta below is attributable to the
# SUBSCRIPTION firing alone (and poll for the async worker-backed delivery).
[ -n "$ISID" ] && code "delete isolation schedule -> 204" 204 -X DELETE "$B/v1/schedules/$ISID"
sleep 4   # let a schedule firing already inside a (cold, ~1s+) worker land, so it cannot be mistaken for the delivery below
CI="$(count_or_zero)"
code "PUT widget/9 (auto-publish onChange under isolation)" 204 -X PUT -H "$JA" -d '{"x":"1"}' "$B/v1/widget/9"
CJ="$CI"
for _ in $(seq 1 24); do CJ="$(count_or_zero)"; [ "$CJ" -gt "$CI" ] && break; sleep 0.5; done
[ "$CJ" -gt "$CI" ] && ok "subscription fires under isolation ($CI -> $CJ)" || bad "subscription did not fire under isolation ($CI -> $CJ)"
# ADR-0110: the read gate runs in the PARENT under process isolation, but this
# repo requires both backends to execute the skip path. The anonymous owner can
# still write; revoking with an unmatched reader makes nobody able to read.
sleep 1.3   # beyond the default 1000ms min gap
code "isolation: revoke read on widget/9 (this write is the probe event)" 204 -X PUT -H "$JA" \
  -d '{"x":"2","$policy":{"read":["sub:nobody"]}}' "$B/v1/widget/9"
sleep 4   # a would-be delivery spawns a worker (~1s+ cold)
CK="$(count_or_zero)"
[ "$CK" = "$CJ" ] && ok "isolation: revoked, no delivery (count stable at $CK)" || bad "isolation: a delivery fired after the revocation ($CJ -> $CK)"
# A PUT merges attributes (it does not drop the stored $policy), so the re-grant writes one.
code "isolation: re-grant (read: public)" 204 -X PUT -H "$JA" -d '{"x":"3","$policy":{"read":["public"]}}' "$B/v1/widget/9"
CL="$CK"; for _ in $(seq 1 24); do CL="$(count_or_zero)"; [ "$CL" -gt "$CK" ] && break; sleep 0.5; done
[ "$CL" -gt "$CK" ] && ok "isolation: re-granted, deliveries resume ($CK -> $CL)" || bad "isolation: no delivery after the re-grant ($CK -> $CL)"
[ -n "$SIDI" ] && code "delete isolation subscription -> 204" 204 -X DELETE "$B/v1/subscriptions/$SIDI"

# ---------------------------------------------------------------------------
# restact#609: a schedule deleted with 204 never fires again, in memory, in the store, or after a restart.
# Each schedule is deleted at a random point in its firing cycle, so some DELETEs land inside a running sweep.
resurrect_check() {
  local p="$1" settle="$2" n=12 i id ids= alive c1 c2 c3
  deploy_targets "$p"
  for i in $(seq 1 $n); do
    id="$(curl -gs -X POST -H "$JA" -d '{"target":"npc:tick","intervalSeconds":1}' "$B/v1/schedules" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
    [ -n "$id" ] || { bad "[$p] schedule $i not registered"; continue; }
    sleep "1.$((RANDOM % 10))$((RANDOM % 10))"
    code "[$p] delete schedule $i -> 204" 204 -X DELETE "$B/v1/schedules/$id"
    ids="$ids $id"
  done
  sleep "$settle"
  alive=0; for id in $ids; do case "$(curl -gs "$B/v1/schedules")" in *"$id"*) alive=$((alive+1));; esac; done
  [ "$alive" = 0 ] && ok "[$p] no deleted schedule is listed after the settle" || bad "[$p] $alive of $n deleted schedules are still listed"
  c1="$(count_or_zero)"; sleep 3; c2="$(count_or_zero)"
  [ "$c1" = "$c2" ] && ok "[$p] the target stopped firing (count stable at $c1)" || bad "[$p] a deleted schedule kept firing ($c1 -> $c2)"
  start_host_same ${RESTACT_RESURRECT_ISO:+RESTACT_ISOLATION=$RESTACT_RESURRECT_ISO} || return
  sleep 3
  alive=0; for id in $ids; do case "$(curl -gs "$B/v1/schedules")" in *"$id"*) alive=$((alive+1));; esac; done
  [ "$alive" = 0 ] && ok "[$p] no deleted schedule is loaded after a restart" || bad "[$p] $alive deleted schedules came back after a restart"
  c3="$(count_or_zero)"; sleep 3
  [ "$c3" = "$(count_or_zero)" ] && ok "[$p] nothing fires after the restart" || bad "[$p] a deleted schedule fired after the restart"
}
say "restact#609: a deleted schedule never fires again (in-process)"
start_host || exit 1
RESTACT_RESURRECT_ISO= resurrect_check "delete-race" 3
say "restact#609: a deleted schedule never fires again (process isolation)"
start_host RESTACT_ISOLATION=process || exit 1
RESTACT_RESURRECT_ISO=process resurrect_check "delete-race-isolation" 6

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
