#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
. "$(dirname "${BASH_SOURCE[0]}")/lib/pg-db.sh"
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
#
# RESTACT_DATABASE_URL set (an admin URL on a PostgreSQL server): the whole suite against the PostgreSQL backend,
# with a `--features postgres` host and a fresh database wherever the filesystem run takes a fresh data directory.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init schedule; LOG="$RUN_DIR/host.log"
PG_ADMIN_URL="${RESTACT_DATABASE_URL:-}"; PG_PREFIX=sched
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody(){ local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — must NOT contain *$w*, got '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   {
  local rc=$?; stop_host
  pg_drop_db
  [ -n "$DATA" ] && rm -rf "$DATA"
  run_dir_finish "$rc"
}
trap cleanup EXIT

# start_host [extra KEY=VAL env...] — a fresh data dir, or a fresh database.
start_host() {
  stop_host
  if [ -n "$PG_ADMIN_URL" ]; then
    pg_fresh_db || { bad "could not create a database"; return 1; }
    start_host_same "$@"; return
  fi
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-schedule.XXXXXX")"
  start_host_same "$@"
}
# start_host_same [env...] — restart over the CURRENT data dir or database (persistence).
start_host_same() {
  stop_host
  local store=(RESTACT_DATA_DIR="$DATA")
  # The throwaway server offers no TLS, so the host needs the loopback opt-out.
  [ -n "$PG_ADMIN_URL" ] && store=(RESTACT_DATABASE_URL="$PG_URL" RESTACT_PG_ALLOW_PLAINTEXT=1)
  # ADR-0113: an authenticated host defaults to strict; this script's fixtures deploy onto absent objects, so pin implicit (measured: 409 on every deploy otherwise)
  env RESTACT_OBJECT_BINDING=implicit "${store[@]}" RESTACT_SCHEDULE_MIN_INTERVAL_SECS=1 "$@" \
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
    --data-binary "$TICK" "$B/act/modules?verb=npc:tick&kind=action&lang=text/javascript&$WALL"
  code "[$p] deploy npc:peek (function)" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$PEEK" "$B/act/modules?verb=npc:peek&kind=function&lang=text/javascript&$WALL"
}

# The current firing count on `npc` (0 when the object doesn't exist yet).
count() { curl -gs "$B/act/npc" | sed -n 's/.*"count":"\([0-9]*\)".*/\1/p'; }
count_or_zero() { local c; c="$(count)"; echo "${c:-0}"; }

say "Build host"
FEATURES=()
if [ -n "$PG_ADMIN_URL" ]; then
  command -v psql >/dev/null 2>&1 || command -v docker >/dev/null 2>&1 || { echo "RESTACT_DATABASE_URL is set but neither psql nor docker is available"; exit 2; }
  FEATURES=(--features postgres)
fi
cargo build -p restactd ${FEATURES[@]+"${FEATURES[@]}"} >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
if [ ! -f "$JS_RUNNER" ]; then
  [ "${RESTACT_REQUIRE_JS:-}" = 1 ] && { echo "RESTACT_REQUIRE_JS=1 but the JS runner is not built (scripts/build-js-runner.sh)"; exit 2; }
  echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0
fi

# ---------------------------------------------------------------------------
say "Schedules: registration validation + live firing (in-process backend)"
start_host || exit 1
deploy_targets "inproc"
body "discovery advertises schedules"          '"schedules"'          "$B/.well-known/restact"
body "discovery advertises verb-subscriptions" '"verb-subscriptions"' "$B/.well-known/restact"
# ADR-0110: the read gate is REQUIRED alongside verb-subscriptions.
body "discovery advertises verb-subscriptions-read-gate" '"verb-subscriptions-read-gate"' "$B/.well-known/restact"

code "register: unresolvable target -> 400" 400 -X POST -H "$JA" \
  -d '{"target":"no:such","intervalSeconds":1}' "$B/act/schedules"
code "register: function target -> 400" 400 -X POST -H "$JA" \
  -d '{"target":"npc:peek","intervalSeconds":1}' "$B/act/schedules"
code "register: below the interval floor -> 400" 400 -X POST -H "$JA" \
  -d '{"target":"npc:tick","intervalSeconds":0}' "$B/act/schedules"

REG="$(curl -gs -X POST -H "$JA" -d '{"target":"npc:tick","intervalSeconds":1}' "$B/act/schedules")"
SID="$(printf '%s' "$REG" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
case "$REG" in *'"intervalSeconds":1'*) ok "schedule registered ($SID)";; *) bad "registration failed: $REG";; esac
body "schedule listed in the collection" "$SID" "$B/act/schedules"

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
body "lastFiredAt persisted on the record" '"lastFiredAt"' "$B/act/schedules/$SID"

# ---------------------------------------------------------------------------
say "Restart over the same data dir: resume, never burst"
# Re-read the baseline immediately before the stop: the schedule keeps firing
# through the assertion above, and a stale C1 inflates the resume GAIN below by
# every firing that happened in between.
C1="$(count_or_zero)"
stop_host
sleep 4   # downtime worth ~4 missed 1s intervals
start_host_same || exit 1
body "registration survived the restart" "$SID" "$B/act/schedules"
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
code "delete the schedule -> 204" 204 -X DELETE "$B/act/schedules/$SID"
sleep 2.2
C3="$(count_or_zero)"; sleep 1.3; C4="$(count_or_zero)"
[ "$C3" = "$C4" ] && ok "deleted schedule is inert (count stable at $C3)" || bad "deleted schedule still fired ($C3 -> $C4)"

# ADR-0110: a subscription binds an EXISTING, readable topic object, so the
# topic is created first and the firing is its next write (an onChange).
code "PUT widget/7 (creates the topic object)" 201 -X PUT -H "$JA" -d '{"color":"red"}' "$B/act/widget/7"
C4="$(count_or_zero)"
SUBREG="$(curl -gs -X POST -H "$JA" -d '{"topic":"widget/7","target":"npc:tick"}' "$B/act/subscriptions")"
SUBID="$(printf '%s' "$SUBREG" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[ -n "$SUBID" ] && ok "subscription registered ($SUBID)" || bad "subscription registration failed: $SUBREG"
code "PUT widget/7 (auto-publishes onChange)" 204 -X PUT -H "$JA" -d '{"color":"teal"}' "$B/act/widget/7"
sleep 1.0
C5="$(count_or_zero)"
[ "$C5" -gt "$C4" ] && ok "subscription fired on the published event ($C4 -> $C5)" || bad "subscription did not fire ($C4 -> $C5)"
code "delete the subscription -> 204" 204 -X DELETE "$B/act/subscriptions/$SUBID"

# ---------------------------------------------------------------------------
# Strict registration bodies, 405 on an item write, and the `dueAt` firing input
# (feature `registration-outcomes`). One function, run on both executor backends.
RECORD='function invoke(i){ if (!obj.get("first")) obj.set("first", String(i)); obj.set("last", String(i)); var n = Number(obj.get("n")||"0")+1; obj.set("n", String(n)); return "ok"; }'
jget() { python3 -c "import sys,json
try: v=json.load(sys.stdin)
except Exception: print(''); sys.exit(0)
for k in sys.argv[1].split('.'):
    v = v.get(k) if isinstance(v, dict) else None
print('' if v is None else v)" "$1"; }

strict_cells() {
  local p="$1" reg id c al first due fired created
  code "[$p] deploy rec:run (records its input)" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$RECORD" "$B/act/modules?verb=rec:run&kind=action&lang=text/javascript&$WALL"
  body "[$p] discovery advertises registration-outcomes" '"registration-outcomes"' "$B/.well-known/restact"

  # Strict bodies: refused 400, and nothing is created.
  code "[$p] unknown member on a schedule -> 400" 400 -X POST -H "$JA" \
    -d '{"target":"rec:run","intervalSeconds":3600,"bogus":1}' "$B/act/schedules"
  code "[$p] a server-written member (createdAt) in the body -> 400" 400 -X POST -H "$JA" \
    -d '{"target":"rec:run","intervalSeconds":3600,"createdAt":1}' "$B/act/schedules"
  code "[$p] string intervalSeconds -> 400" 400 -X POST -H "$JA" \
    -d '{"target":"rec:run","intervalSeconds":"3600"}' "$B/act/schedules"
  code "[$p] unknown member on a subscription -> 400" 400 -X POST -H "$JA" \
    -d '{"target":"rec:run","topic":"@host/strict","bogus":1}' "$B/act/subscriptions"
  code "[$p] null event on a subscription -> 400" 400 -X POST -H "$JA" \
    -d '{"target":"rec:run","topic":"@host/strict","event":null}' "$B/act/subscriptions"
  code "[$p] numeric event on a subscription -> 400" 400 -X POST -H "$JA" \
    -d '{"target":"rec:run","topic":"@host/strict","event":5}' "$B/act/subscriptions"
  nbody "[$p] the refused creates left nothing behind" '"id"' "$B/act/schedules"

  # Every other method on an item: 405, an Allow without PUT/PATCH, a problem body.
  reg="$(curl -gs -X POST -H "$JA" -d '{"target":"rec:run","intervalSeconds":3600}' "$B/act/schedules")"
  id="$(printf '%s' "$reg" | jget id)"
  [ -n "$id" ] && ok "[$p] interval schedule registered ($id)" || bad "[$p] registration failed: $reg"
  nbody "[$p] a schedule that has not fired has no lastFiredAt" '"lastFiredAt"' "$B/act/schedules/$id"
  for m in PUT PATCH POST; do
    code "[$p] $m on an item -> 405" 405 -X "$m" -H "$JA" -d '{"target":"rec:run","intervalSeconds":5}' "$B/act/schedules/$id"
    c="$(curl -gs -i -X "$m" -H "$JA" -d '{}' "$B/act/schedules/$id")"
    al="$(printf '%s' "$c" | tr -d '\r' | grep -i '^allow:' | head -1)"
    case "$al" in *GET*DELETE*|*DELETE*GET*) ok "[$p] $m: Allow names GET and DELETE";; *) bad "[$p] $m: no Allow naming GET and DELETE: '$al'";; esac
    case "$al" in *PUT*|*PATCH*) bad "[$p] $m: Allow names PUT or PATCH: '$al'";; *) ok "[$p] $m: Allow omits PUT and PATCH";; esac
    case "$c" in *'"restact_code":"method-not-allowed"'*) ok "[$p] $m: method-not-allowed problem body";; *) bad "[$p] $m: no method-not-allowed body: $c";; esac
  done
  code "[$p] delete the interval schedule" 204 -X DELETE "$B/act/schedules/$id"

  # The firing input carries dueAt (the time it was due) beside firedAt; lastFiredAt appears once it has fired.
  reg="$(curl -gs -X POST -H "$JA" -d '{"target":"rec:run","intervalSeconds":1}' "$B/act/schedules")"
  id="$(printf '%s' "$reg" | jget id)"; created="$(printf '%s' "$reg" | jget createdAt)"
  [ -n "$id" ] && ok "[$p] 1 s schedule registered ($id)" || bad "[$p] registration failed: $reg"
  [ "$(printf '%s' "$reg" | jget nextFireAt)" = "$((created+1))" ] && ok "[$p] a new schedule's nextFireAt is creation plus the interval" || bad "[$p] nextFireAt: $reg"
  c=""; for _ in $(seq 1 100); do c="$(curl -gs "$B/act/rec" | jget n)"; [ -n "$c" ] && [ "$c" -ge 1 ] && break; sleep 0.2; done
  [ -n "$c" ] && [ "$c" -ge 1 ] && ok "[$p] the schedule fired" || bad "[$p] the schedule did not fire (n=$c)"
  # The first firing's input is kept, so the check does not depend on which later firing wrote last.
  first="$(curl -gs "$B/act/rec" | jget first)"
  due="$(printf '%s' "$first" | jget dueAt)"; fired="$(printf '%s' "$first" | jget firedAt)"
  [ -n "$due" ] && [ -n "$fired" ] && [ "$due" = "$((created+1))" ] && [ "$due" -le "$fired" ] \
    && ok "[$p] the first firing's dueAt ($due) is creation plus the interval and not after firedAt ($fired)" || bad "[$p] firing input dueAt='$due' firedAt='$fired' created=$created; input: $first"
  [ -n "$(curl -gs "$B/act/schedules/$id" | jget lastFiredAt)" ] && ok "[$p] lastFiredAt appears once it has fired" || bad "[$p] no lastFiredAt after a firing"
  curl -gs -o /dev/null -X DELETE "$B/act/schedules/$id"
}

say "Strict bodies and dueAt (in-process backend)"
start_host || exit 1
strict_cells "inproc"
say "Strict bodies and dueAt (process isolation)"
start_host RESTACT_ISOLATION=process || exit 1
strict_cells "isolation"

# ---------------------------------------------------------------------------
say "Kill switch: RESTACT_DISABLE_SCHEDULES"
start_host RESTACT_DISABLE_SCHEDULES=1 || exit 1
deploy_targets "killswitch"
nbody "discovery omits the schedules token" '"schedules"' "$B/.well-known/restact"
body "schedules off, events on: discovery still advertises registration-outcomes" '"registration-outcomes"' "$B/.well-known/restact"
code "registration refused -> 501" 501 -X POST -H "$JA" \
  -d '{"target":"npc:tick","intervalSeconds":1}' "$B/act/schedules"

# ---------------------------------------------------------------------------
say "Kill switches: schedules and events both off withdraw registration-outcomes (ADR-0146 D7)"
start_host RESTACT_DISABLE_SCHEDULES=1 RESTACT_DISABLE_EVENTS=1 || exit 1
nbody "both off: discovery omits registration-outcomes" '"registration-outcomes"' "$B/.well-known/restact"

# ---------------------------------------------------------------------------
say "Kill switch: RESTACT_DISABLE_EVENTS withdraws BOTH subscription tokens (ADR-0110 D6)"
start_host RESTACT_DISABLE_EVENTS=1 || exit 1
nbody "events off: discovery omits verb-subscriptions" '"verb-subscriptions"' "$B/.well-known/restact"
nbody "events off: discovery omits verb-subscriptions-read-gate" '"verb-subscriptions-read-gate"' "$B/.well-known/restact"
# #1092: Restact-Read-Set(-Coarse) rides the same switch as `targeted-invalidation`, so with eventing off a
# ui+json view that reads an object carries neither header (the control below proves it carries one with eventing on).
RSV='function invoke(i){ obj.getAt("rs1092/data","k"); return "{}"; }'
rs_headers() {
  curl -gs -o /dev/null -D - "$B/act/rs1092:view" | tr -d '\r' | tr 'A-Z' 'a-z'
}
rs_setup() {
  code "[$1] seed rs1092/data" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/rs1092/data"
  code "[$1] deploy rs1092:view (ui+json)" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$RSV" \
    "$B/act/modules?verb=rs1092:view&kind=function&produces=application%2Fvnd.restact.ui%2Bjson&lang=text/javascript&$WALL"
}
rs_setup "events off"
H="$(rs_headers)"
case "$H" in *"application/vnd.restact.ui+json"*) ok "events off: the ui+json view ran" ;; *) bad "events off: the view did not answer ui+json: $H" ;; esac
nbody "events off: discovery omits targeted-invalidation" '"targeted-invalidation"' "$B/.well-known/restact"
case "$H" in *"restact-read-set"*) bad "events off: a Restact-Read-Set header was emitted without targeted-invalidation (#1092)" ;; *) ok "events off: no Restact-Read-Set(-Coarse) header" ;; esac
start_host || exit 1
rs_setup "events on"
body "events on: discovery advertises targeted-invalidation" '"targeted-invalidation"' "$B/.well-known/restact"
case "$(rs_headers)" in *"restact-read-set: rs1092/data"*) ok "events on (control): the exact Restact-Read-Set is emitted" ;; *) bad "events on (control): no Restact-Read-Set for rs1092/data" ;; esac
start_host RESTACT_DISABLE_EVENTS=1 || exit 1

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
    "$B/act/modules?verb=npc:tick&kind=action&lang=text/javascript&$WALL"
  code "anonymous registration under auth -> 401" 401 -X POST -H "$JA" \
    -d '{"target":"npc:tick","intervalSeconds":1}' "$B/act/schedules"
  AREG="$(curl -gs -X POST -H "$JA" -H "Authorization: Bearer $ALICE" \
    -d '{"target":"npc:tick","intervalSeconds":1}' "$B/act/schedules")"
  ASID="$(printf '%s' "$AREG" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
  [ -n "$ASID" ] && ok "alice registered ($ASID)" || bad "alice registration failed: $AREG"
  nbody "bob's listing omits alice's schedule" "$ASID" -H "Authorization: Bearer $BOB" "$B/act/schedules"
  code  "bob GET by id -> 404 (owner-scoped)" 404 -H "Authorization: Bearer $BOB" "$B/act/schedules/$ASID"
  code  "bob DELETE -> 404 (owner-scoped)" 404 -X DELETE -H "Authorization: Bearer $BOB" "$B/act/schedules/$ASID"

  # ADR-0110: verb subscriptions are read-gated at registration and at every
  # delivery. bob's target is his OWN action (bound to `bnpc`), so his firings
  # are observable on an object he owns.
  AH="Authorization: Bearer $ALICE"; BH="Authorization: Bearer $BOB"
  bcount() { curl -gs -H "$BH" "$B/act/bnpc" | sed -n 's/.*"count":"\([0-9]*\)".*/\1/p'; }
  bcount0() { local c; c="$(bcount)"; echo "${c:-0}"; }
  code "deploy bnpc:tick (bob)" 201 -X POST -H 'Content-Type: text/javascript' -H "$BH" \
    --data-binary "$TICK" "$B/act/modules?verb=bnpc:tick&kind=action&lang=text/javascript&$WALL"
  code "alice PUT secret/1 (read: owner only)" 201 -X PUT -H "$JA" -H "$AH" \
    -d '{"s":"v","$policy":{"read":["owner"]}}' "$B/act/secret/1"
  code "bob registering on alice's unreadable object -> 404" 404 -X POST -H "$JA" -H "$BH" \
    -d '{"topic":"secret/1","target":"bnpc:tick"}' "$B/act/subscriptions"
  code "bob registering on an absent topic -> 404 (identical refusal)" 404 -X POST -H "$JA" -H "$BH" \
    -d '{"topic":"secret/never","target":"bnpc:tick"}' "$B/act/subscriptions"
  code "alice PUT shared/1 (read: owner + bob)" 201 -X PUT -H "$JA" -H "$AH" \
    -d '{"v":"0","$policy":{"read":["owner","sub:bob"]}}' "$B/act/shared/1"
  GREG="$(curl -gs -X POST -H "$JA" -H "$BH" -d '{"topic":"shared/1","target":"bnpc:tick"}' "$B/act/subscriptions")"
  case "$GREG" in *'"owner":"bob"'*) ok "bob registered on the topic he can read";; *) bad "bob's readable registration failed: $GREG";; esac
  code "alice PUT shared/1 (v1, still readable)" 204 -X PUT -H "$JA" -H "$AH" \
    -d '{"v":"1","$policy":{"read":["owner","sub:bob"]}}' "$B/act/shared/1"
  G1=0; for _ in $(seq 1 50); do G1="$(bcount0)"; [ "$G1" -ge 1 ] && break; sleep 0.1; done
  [ "$G1" -ge 1 ] && ok "granted: the subscription fires (count=$G1)" || bad "granted: the subscription did not fire (count=$G1)"
  sleep 1.3   # beyond the default 1000ms min gap
  code "alice revokes bob's read (this write is the probe event)" 204 -X PUT -H "$JA" -H "$AH" \
    -d '{"v":"2","$policy":{"read":["owner"]}}' "$B/act/shared/1"
  sleep 2.5
  G2="$(bcount0)"
  [ "$G2" = "$G1" ] && ok "revoked: no delivery (count stable at $G2)" || bad "revoked: a delivery fired after the revocation ($G1 -> $G2)"
  code "alice re-grants bob's read" 204 -X PUT -H "$JA" -H "$AH" \
    -d '{"v":"3","$policy":{"read":["owner","sub:bob"]}}' "$B/act/shared/1"
  G3="$G2"; for _ in $(seq 1 50); do G3="$(bcount0)"; [ "$G3" -gt "$G2" ] && break; sleep 0.1; done
  [ "$G3" -gt "$G2" ] && ok "re-granted: deliveries resume ($G2 -> $G3)" || bad "re-granted: no delivery after the re-grant ($G2 -> $G3)"
else
  echo "  (skip) auth section — openssl unavailable"
fi

# ---------------------------------------------------------------------------
say "Process isolation (ADR-0019): the firing path runs in a worker"
start_host RESTACT_ISOLATION=process || exit 1
deploy_targets "isolation"
# ADR-0110: a subscription binds an EXISTING topic (see widget/7 above). Both
# topics are created here, seconds before anything subscribes, so the tap has
# long finished with their creating events and none can arrive late as a
# delivery to a subscription registered afterwards.
code "PUT widget/9 (creates the topic object)" 201 -X PUT -H "$JA" -d '{"x":"0"}' "$B/act/widget/9"
code "PUT widget/10 (creates the fence topic object)" 201 -X PUT -H "$JA" -d '{"f":"0"}' "$B/act/widget/10"
IREG="$(curl -gs -X POST -H "$JA" -d '{"target":"npc:tick","intervalSeconds":1}' "$B/act/schedules")"
ISID="$(printf '%s' "$IREG" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[ -n "$ISID" ] && ok "schedule registered under isolation ($ISID)" || bad "registration failed: $IREG"
# Each isolation firing spawns a worker subprocess (5-7 s cold under heavy load),
# and the sweep serializes firings: poll up to 30 s for two firings rather than
# assuming the 1 s cadence holds in wall-clock time.
CI=0
for _ in $(seq 1 60); do CI="$(count_or_zero)"; [ "$CI" -ge 2 ] && break; sleep 0.5; done
[ "$CI" -ge 2 ] && ok "schedule fires through the worker backend (count=$CI)" || bad "no firing under isolation (count=$CI)"
# The subscription targets get their OWN objects (`sub`, `fence`), so a schedule
# firing can never touch their records (restact#610: one shared counter let a
# schedule's last in-flight firing, or the late delivery of the topic-creating
# PUT, be mistaken for the delivery under test). Each delivery APPENDS the event
# it carried to `log`, so the assertions attribute by content: which event (its
# seq) reached the subscription, never how many things moved a counter. Quotes
# and slashes are stripped so the log is a plain JSON string a sed can read
# back; one delivery looks like `{data:{...},event:onChange,seq:N,...}`.
SUBTICK='function invoke(i){ obj.set("log", (obj.get("log")||"") + "|" + String(i).replace(/[^A-Za-z0-9:,_{}]/g, "")); return "ok"; }'
code "[isolation] deploy sub:tick (subscription target, own object)" 201 -X POST -H 'Content-Type: text/javascript' \
  --data-binary "$SUBTICK" "$B/act/modules?verb=sub:tick&kind=action&lang=text/javascript&$WALL"
code "[isolation] deploy fence:tick (ordering fence, own object)" 201 -X POST -H 'Content-Type: text/javascript' \
  --data-binary "$SUBTICK" "$B/act/modules?verb=fence:tick&kind=action&lang=text/javascript&$WALL"
sublog()   { curl -gs "$B/act/sub"   | sed -n 's/.*"log":"\([^"]*\)".*/\1/p'; }
fencelog() { curl -gs "$B/act/fence" | sed -n 's/.*"log":"\([^"]*\)".*/\1/p'; }
entries()  { printf '%s' "$1" | tr -cd '|' | wc -c | tr -d ' '; }
maxseq()   { local m; m="$(printf '%s' "$1" | grep -o 'seq:[0-9]*' | cut -d: -f2 | sort -n | tail -1)"; echo "${m:-0}"; }
FENCES=0
# fence — publish on the fence topic and wait (bounded) for its delivery. The
# event tap delivers one event at a time in publish order, so once the fence
# lands, every event published before it has already been decided (delivered or
# skipped): a settled point to assert on, with no sleep standing in for it. The
# fence landing is also the proof the host processed what came before.
fence() {
  FENCES=$((FENCES+1))
  curl -gs -o /dev/null -X PUT -H "$JA" -d "{\"f\":\"$FENCES\"}" "$B/act/widget/10"
  local _
  local n
  for _ in $(seq 1 60); do
    n="$(entries "$(fencelog)")"
    # More entries than fences published means a stray delivery: every later fence
    # would be one behind, so fail rather than settle on the wrong point.
    [ "$n" -gt "$FENCES" ] && { bad "isolation: fence log has $n entries for $FENCES fences"; return 1; }
    [ "$n" -eq "$FENCES" ] && return 0; sleep 0.5
  done
  bad "isolation: fence $FENCES never landed (log: '$(fencelog)')"; return 1
}

SUBI="$(curl -gs -X POST -H "$JA" -d '{"topic":"widget/9","target":"sub:tick"}' "$B/act/subscriptions")"
SIDI="$(printf '%s' "$SUBI" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[ -n "$SIDI" ] && ok "subscription registered under isolation ($SIDI)" || bad "subscription registration failed: $SUBI"
FENI="$(curl -gs -X POST -H "$JA" -d '{"topic":"widget/10","target":"fence:tick"}' "$B/act/subscriptions")"
FIDI="$(printf '%s' "$FENI" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
[ -n "$FIDI" ] && ok "fence subscription registered ($FIDI)" || bad "fence subscription registration failed: $FENI"

# Settle the schedule: DELETE, then wait (bounded) until the listing is empty
# and the schedule's counter is stable across two reads 2 s apart. That can't
# rule out a firing still in a slow worker, but the subscription's records are
# separate objects, so a late firing cannot touch what is asserted below.
[ -n "$ISID" ] && code "delete isolation schedule -> 204" 204 -X DELETE "$B/act/schedules/$ISID"
SETTLED=0; PREV=-1
for _ in $(seq 1 15); do
  LISTING="$(curl -gs "$B/act/schedules")"; NOW="$(count_or_zero)"
  if [ "$NOW" = "$PREV" ] && ! printf '%s' "$LISTING" | grep -q '"id"'; then SETTLED=1; break; fi
  PREV="$NOW"; sleep 2
done
[ "$SETTLED" = 1 ] && ok "isolation: schedule gone and its counter settled (npc=$NOW)" || bad "isolation: schedule did not settle within 30s (npc=$PREV -> $NOW; listing: $LISTING)"

# Everything published so far is decided once a fence lands; read the high-water
# mark of delivered event seqs, then make the write under test.
fence
sleep 1.3   # beyond the default 1000ms min gap
S0="$(maxseq "$(sublog)")"
code "PUT widget/9 (auto-publish onChange under isolation)" 204 -X PUT -H "$JA" -d '{"x":"1"}' "$B/act/widget/9"
fence
S1="$(maxseq "$(sublog)")"
[ "$S1" -gt "$S0" ] && ok "subscription fires under isolation (delivered event seq $S0 -> $S1)" || bad "subscription did not fire under isolation (seq $S0 -> $S1; log: '$(sublog)')"
# ADR-0110: the read gate runs in the PARENT under process isolation, but this
# repo requires both backends to execute the skip path. The anonymous owner can
# still write; revoking with an unmatched reader makes nobody able to read.
sleep 1.3   # beyond the default 1000ms min gap
code "isolation: revoke read on widget/9 (this write is the probe event)" 204 -X PUT -H "$JA" \
  -d '{"x":"2","$policy":{"read":["sub:nobody"]}}' "$B/act/widget/9"
fence   # the probe's delivery decision is made by the time this returns
S2="$(maxseq "$(sublog)")"
[ "$S2" = "$S1" ] && ok "isolation: revoked, the probe event was never delivered (newest delivered seq stays $S2)" || bad "isolation: the revoked probe event was delivered (seq $S1 -> $S2; log: '$(sublog)')"
# A PUT merges attributes (it does not drop the stored $policy), so the re-grant writes one.
code "isolation: re-grant (read: public)" 204 -X PUT -H "$JA" -d '{"x":"3","$policy":{"read":["public"]}}' "$B/act/widget/9"
sleep 1.3   # past the fence subscription's min gap since the previous fence
fence
S3="$(maxseq "$(sublog)")"
[ "$S3" -gt "$S2" ] && ok "isolation: re-granted, deliveries resume (delivered event seq $S2 -> $S3)" || bad "isolation: no delivery after the re-grant (seq $S2 -> $S3; log: '$(sublog)')"
[ -n "$SIDI" ] && code "delete isolation subscription -> 204" 204 -X DELETE "$B/act/subscriptions/$SIDI"
[ -n "$FIDI" ] && code "delete fence subscription -> 204" 204 -X DELETE "$B/act/subscriptions/$FIDI"

# ---------------------------------------------------------------------------
# restact#609: a schedule deleted with 204 never fires again, in memory, in the store, or after a restart.
# Each schedule is deleted at a random point in its firing cycle, so some DELETEs land inside a running sweep.
resurrect_check() {
  local p="$1" settle="$2" n=12 i id ids= alive c1 c2 c3
  deploy_targets "$p"
  for i in $(seq 1 $n); do
    id="$(curl -gs -X POST -H "$JA" -d '{"target":"npc:tick","intervalSeconds":1}' "$B/act/schedules" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
    [ -n "$id" ] || { bad "[$p] schedule $i not registered"; continue; }
    sleep "1.$((RANDOM % 10))$((RANDOM % 10))"
    code "[$p] delete schedule $i -> 204" 204 -X DELETE "$B/act/schedules/$id"
    ids="$ids $id"
  done
  sleep "$settle"
  alive=0; for id in $ids; do case "$(curl -gs "$B/act/schedules")" in *"$id"*) alive=$((alive+1));; esac; done
  [ "$alive" = 0 ] && ok "[$p] no deleted schedule is listed after the settle" || bad "[$p] $alive of $n deleted schedules are still listed"
  c1="$(count_or_zero)"; sleep 3; c2="$(count_or_zero)"
  [ "$c1" = "$c2" ] && ok "[$p] the target stopped firing (count stable at $c1)" || bad "[$p] a deleted schedule kept firing ($c1 -> $c2)"
  start_host_same ${RESTACT_RESURRECT_ISO:+RESTACT_ISOLATION=$RESTACT_RESURRECT_ISO} || return
  sleep 3
  alive=0; for id in $ids; do case "$(curl -gs "$B/act/schedules")" in *"$id"*) alive=$((alive+1));; esac; done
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

# ---------------------------------------------------------------------------
# restact#311: a verb publishes only on topics it has authority over, and every delivered event carries who
# published it. A verb's attempt at a lifecycle name is refused (403) and the subscription target never runs; a
# verb's other event arrives stamped with the verb's route pattern; a data-plane write arrives stamped as the host.
publisher_check() {
  local p="$1" i out
  local REC='function invoke(i){ obj.set("log", (obj.get("log")||"") + "|" + String(i).replace(/[^A-Za-z0-9:,_{}]/g, "")); return "ok"; }'
  local OC='function invoke(i){ publish("pubint/t", "onChange", "{}"); return "x"; }'
  local PING='function invoke(i){ publish("pubint/t", "ping", "{}"); return "x"; }'
  deploy_js() { code "[$p] deploy $1" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$2" "$B/act/modules?verb=$1&kind=action&lang=text/javascript&event=allow&$WALL"; }
  deploy_js pubr1:rec "$REC"; deploy_js pubr2:rec "$REC"; deploy_js pubint:onchg "$OC"; deploy_js pubint:ping "$PING"
  code "[$p] create the topic object" 201 -X PUT -H "$JA" -d '{"k":"1"}' "$B/act/pubint/t"
  local s1 s2
  s1="$(curl -gs -X POST -H "$JA" -d '{"topic":"pubint/t","target":"pubr1:rec","event":"ping"}' "$B/act/subscriptions")"
  s2="$(curl -gs -X POST -H "$JA" -d '{"topic":"pubint/t","target":"pubr2:rec","event":"onChange"}' "$B/act/subscriptions")"
  case "$s1$s2" in *'"id"'*'"id"'*) ok "[$p] both subscriptions registered";; *) bad "[$p] subscription registration failed: $s1 $s2"; return;; esac
  local log1 log2
  log1() { curl -gs "$B/act/pubr1" | sed -n 's/.*"log":"\([^"]*\)".*/\1/p'; }
  log2() { curl -gs "$B/act/pubr2" | sed -n 's/.*"log":"\([^"]*\)".*/\1/p'; }
  # The forbidden publish: 403, and nothing is delivered to the onChange subscription.
  code "[$p] a verb publishing onChange is refused" 403 -X POST "$B/act/pubint:onchg"
  # Positive control + fence: a ping from a verb is delivered, so the tap has decided everything before it.
  code "[$p] a verb publishing ping succeeds" 200 -X POST "$B/act/pubint:ping"
  local L1=""; for i in $(seq 1 60); do L1="$(log1)"; [ -n "$L1" ] && break; sleep 0.5; done
  case "$L1" in *"publisher:{kind:verb,verb:pubint:ping}"*) ok "[$p] the delivered ping carries the verb's route pattern";;
    *) bad "[$p] the delivered ping lacks the verb stamp (log1='$L1'; host log: $(tail -3 "$LOG"))";; esac
  [ -z "$(log2)" ] && ok "[$p] the refused onChange never invoked its subscription target" \
    || bad "[$p] the onChange subscription target ran after a refused publish (log2='$(log2)')"
  # A data-plane write is the host's: its onChange arrives stamped as the host.
  code "[$p] data-plane PUT (auto-publishes onChange)" 204 -X PUT -H "$JA" -d '{"k":"2"}' "$B/act/pubint/t"
  local L2=""; for i in $(seq 1 60); do L2="$(log2)"; [ -n "$L2" ] && break; sleep 0.5; done
  case "$L2" in *"publisher:{kind:host}"*) ok "[$p] the data-plane onChange carries the host stamp";;
    *) bad "[$p] the data-plane onChange lacks the host stamp (log2='$L2')";; esac
}
say "restact#311: delivered events carry their publisher (in-process)"
start_host || exit 1
publisher_check "publisher"
say "restact#311: delivered events carry their publisher (process isolation)"
start_host RESTACT_ISOLATION=process || exit 1
publisher_check "publisher-isolation"

# ---------------------------------------------------------------------------
# restact#1044: a slow target of one owner must not delay another owner's firings. Alice registers four
# schedules whose target busy-waits 3 s and counts its completions; bob registers one fast schedule. The cell
# compares the two counts, not bob's against the clock, so a slow disk, which slows both, does not fail it: a fair
# pool gives bob about 3 firings per alice completion, firings awaited one at a time at most 0.5 (restactd#1706).
# Alice's wall limit is lifted so the busy-wait is not cut short.
fairness_check() {
  local p="$1" i r a=0 b=0 t0 BUSY
  BUSY='function invoke(i){ var n = Number(obj.get("n")||"0")+1; obj.set("n", String(n)); var e = Date.now() + 3000; while (Date.now() < e) {} return "slow"; }'
  code "[$p] deploy slow:wait (alice, busy-waits 3 s)" 201 -X POST -H 'Content-Type: text/javascript' -H "$AH" \
    --data-binary "$BUSY" "$B/act/modules?verb=slow:wait&kind=action&lang=text/javascript&wall_ms=30000&fuel=100000000000"
  code "[$p] deploy bnpc:tick (bob)" 201 -X POST -H 'Content-Type: text/javascript' -H "$BH" \
    --data-binary "$TICK" "$B/act/modules?verb=bnpc:tick&kind=action&lang=text/javascript&$WALL"
  for i in 1 2 3 4; do
    code "[$p] alice registers slow schedule $i" 201 -X POST -H "$JA" -H "$AH" -d '{"target":"slow:wait","intervalSeconds":1}' "$B/act/schedules"
  done
  code "[$p] bob registers a fast schedule" 201 -X POST -H "$JA" -H "$BH" -d '{"target":"bnpc:tick","intervalSeconds":1}' "$B/act/schedules"
  # Wait for two alice completions (the control: her targets ran to their end), then read bob's count.
  t0=$(mono_s)
  while :; do
    a="$(curl -gs -m 20 -H "$AH" "$B/act/slow" | sed -n 's/.*"n":"\([0-9]*\)".*/\1/p')"; a="${a:-0}"
    b="$(curl -gs -m 20 -H "$BH" "$B/act/bnpc" | sed -n 's/.*"count":"\([0-9]*\)".*/\1/p')"; b="${b:-0}"
    [ "$a" -ge 2 ] && break
    [ $(( $(mono_s) - t0 )) -ge 60 ] && break
    sleep 0.25
  done
  # A failed read counts as 0; bob's count only grows, so a re-read cannot rescue a starved host.
  for i in 1 2; do
    [ $(( 2 * b )) -ge $(( 3 * a )) ] && break
    sleep 0.5
    r="$(curl -gs -m 20 -H "$BH" "$B/act/bnpc" | sed -n 's/.*"count":"\([0-9]*\)".*/\1/p')"; [ "${r:-0}" -gt "$b" ] && b="$r"
  done
  if [ "$a" -lt 2 ]; then
    bad "[$p] alice's slow firing completed $a times in 60 s: the cell proved nothing"
  elif [ $(( 2 * b )) -ge $(( 3 * a )) ]; then
    ok "[$p] bob's schedule fired $b times while alice's slow firings completed $a"
  else
    bad "[$p] bob's schedule fired only $b times while alice's slow firings completed $a (wanted >= $(( (3 * a + 1) / 2 ))): alice's slow targets delayed another owner's firings"
  fi
}
if command -v openssl >/dev/null 2>&1; then
  say "restact#1044: one owner's slow schedule targets do not delay another owner's (in-process)"
  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1
  fairness_check "fairness"
  say "restact#1044: one owner's slow schedule targets do not delay another owner's (process isolation)"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_ISOLATION=process || exit 1
  fairness_check "fairness-isolation"
else
  echo "  (skip) fairness cell: openssl unavailable"
fi

# ---------------------------------------------------------------------------
# restact#1002: a schedule or subscription records its last firing outcome. A target that throws gives
# `lastOutcome:"error"`, a `lastError.code` from the fixed vocabulary (a guest's own failure is stored under
# a reserved code, never its text) and a counting `consecutiveFailures`, read back from GET /act/schedules/{id}
# and /act/subscriptions/{id}; a schedule also carries a computed `nextFireAt`. A caller cannot set the members
# on POST. Read through python3 so the JSON, not a regex, is what is asserted.
jfield() { # $1 = json, $2 = python expression over `v`
  printf '%s' "$1" | python3 -c "import sys,json
v=json.load(sys.stdin)
try:
  print($2)
except Exception:
  print('')" 2>/dev/null
}
outcome_check() {
  local p="$1" i REG ID V SUB SIDV BOOM='function invoke(i){ throw new Error("SECRET-BOOM-TEXT-9c1e"); }'
  code "[$p] deploy outc:boom (a target that throws)" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$BOOM" "$B/act/modules?verb=outc:boom&kind=action&lang=text/javascript&$WALL"
  # The caller-supplied members are ignored or refused, never stored.
  REG="$(curl -gs -X POST -H "$JA" -d '{"target":"outc:boom","intervalSeconds":1,"lastOutcome":"ok","lastError":{"code":"trap","at":1},"consecutiveFailures":0,"nextFireAt":1}' "$B/act/schedules")"
  ID="$(jfield "$REG" "v['id']")"
  [ -n "$ID" ] || { case "$REG" in *'"status":4'*) ok "[$p] a body naming host-written members was refused";; *) bad "[$p] schedule registration failed: $REG";; esac; REG="$(curl -gs -X POST -H "$JA" -d '{"target":"outc:boom","intervalSeconds":1}' "$B/act/schedules")"; ID="$(jfield "$REG" "v['id']")"; }
  [ -n "$ID" ] || { bad "[$p] no schedule to read"; return; }
  # Assert the caller's value was not taken: either never fired (no outcome yet) or the outcome is the real one.
  V=""; for i in $(seq 1 100); do V="$(curl -gs "$B/act/schedules/$ID")"; [ -n "$(jfield "$V" "v['lastOutcome']")" ] && break; sleep 0.3; done
  [ "$(jfield "$V" "v['lastOutcome']")" = "error" ] && ok "[$p] a throwing schedule target records lastOutcome=error" \
    || bad "[$p] lastOutcome is '$(jfield "$V" "v.get('lastOutcome')")', want error (a caller-supplied ok must not stick): $V"
  case "$(jfield "$V" "v['lastError']['code']")" in
    script-error) ok "[$p] lastError.code comes from the fixed vocabulary (script-error)";;
    *) bad "[$p] lastError.code is '$(jfield "$V" "v['lastError']['code']")', want script-error: $V";; esac
  [ -n "$(jfield "$V" "v['lastError']['at']")" ] && [ "$(jfield "$V" "v['lastError']['at']")" != 1 ] \
    && ok "[$p] lastError.at is the host's firing time" || bad "[$p] lastError.at missing or caller-set: $V"
  case "$V" in *SECRET-BOOM-TEXT*) bad "[$p] the guest's message text is in the schedule record: $V";; *) ok "[$p] the guest's message text is not in the record";; esac
  # Counting streak: keeps climbing while the target keeps failing.
  local N1 N2; N1="$(jfield "$V" "v['consecutiveFailures']")"
  # Poll rather than sleep: a 1 s schedule's next failed firing can take longer than its interval to record under load.
  N2=""; for i in $(seq 1 60); do
    sleep 0.25; V="$(curl -gs "$B/act/schedules/$ID")"; N2="$(jfield "$V" "v['consecutiveFailures']")"
    [ -n "$N1" ] && [ -n "$N2" ] && [ "$N2" -gt "$N1" ] && [ "$N2" -ge 2 ] && break
  done
  [ -n "$N1" ] && [ -n "$N2" ] && [ "$N2" -gt "$N1" ] && [ "$N2" -ge 2 ] && ok "[$p] consecutiveFailures counts up ($N1 -> $N2)" \
    || bad "[$p] consecutiveFailures did not climb ($N1 -> $N2): $V"
  local LF NF; LF="$(jfield "$V" "v['lastFiredAt']")"; NF="$(jfield "$V" "v['nextFireAt']")"
  [ -n "$LF" ] && [ "$NF" = "$((LF + 1))" ] && ok "[$p] nextFireAt = lastFiredAt + intervalSeconds ($LF + 1)" || bad "[$p] nextFireAt='$NF' lastFiredAt='$LF'"
  # The listing renders the same members.
  case "$(curl -gs "$B/act/schedules")" in *'"lastOutcome":"error"'*) ok "[$p] the schedule listing carries lastOutcome";; *) bad "[$p] the listing lacks lastOutcome";; esac
  code "[$p] delete the failing schedule -> 204" 204 -X DELETE "$B/act/schedules/$ID"

  # The subscription twin: a write to the topic object delivers onChange to the throwing target.
  code "[$p] create the topic object" 201 -X PUT -H "$JA" -d '{"k":"1"}' "$B/act/outctopic/1"
  SUB="$(curl -gs -X POST -H "$JA" -d '{"topic":"outctopic/1","target":"outc:boom","event":"onChange"}' "$B/act/subscriptions")"
  SIDV="$(jfield "$SUB" "v['id']")"
  [ -n "$SIDV" ] || { bad "[$p] subscription registration failed: $SUB"; return; }
  for i in 1 2; do code "[$p] publish onChange $i" 204 -X PUT -H "$JA" -d "{\"k\":\"$((i+1))\"}" "$B/act/outctopic/1"; sleep 1.2; done
  V=""; for i in $(seq 1 100); do V="$(curl -gs "$B/act/subscriptions/$SIDV")"; [ "$(jfield "$V" "v['consecutiveFailures']")" = 2 ] && break; sleep 0.3; done
  [ "$(jfield "$V" "v['lastOutcome']")" = "error" ] && [ "$(jfield "$V" "v['consecutiveFailures']")" = 2 ] \
    && ok "[$p] a throwing subscription target records lastOutcome=error, consecutiveFailures=2" || bad "[$p] subscription outcome wrong: $V"
  case "$V" in *SECRET-BOOM-TEXT*) bad "[$p] the guest's message text is in the subscription record: $V";; *) ok "[$p] no guest text in the subscription record";; esac
  [ -z "$(jfield "$V" "v['nextFireAt']")" ] && ok "[$p] a subscription has no nextFireAt" || bad "[$p] a subscription rendered nextFireAt: $V"
  code "[$p] delete the failing subscription -> 204" 204 -X DELETE "$B/act/subscriptions/$SIDV"
}
say "restact#1002: schedules and subscriptions record their last firing outcome (in-process)"
start_host || exit 1
outcome_check "outcomes"
say "restact#1002: schedules and subscriptions record their last firing outcome (process isolation)"
start_host RESTACT_ISOLATION=process || exit 1
outcome_check "outcomes-isolation"

# A quota the target meets WHILE running is an error that counts; only a refusal before the target started skips
# (ADR-0146 D2). The host's per-owner object cap refuses a write mid-run, the guest sees it as a thrown `quota`, and
# the firing must record error/quota on both backends.
objcap_check() {
  local p="$1" MIN="$2" i REG ID V N=0 C
  local GROW='function invoke(i){ for (var k=0;k<20;k++) obj.setAt("qcap/o"+k,"k","v"); return "done"; }'
  code "[$p] deploy qcap:grow (creates 20 objects)" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$GROW" "$B/act/modules?verb=qcap:grow&kind=action&lang=text/javascript&$WALL"
  REG="$(curl -gs -X POST -H "$JA" -d '{"target":"qcap:grow","intervalSeconds":1}' "$B/act/schedules")"
  ID="$(jfield "$REG" "v['id']")"
  [ -n "$ID" ] || { bad "[$p] schedule registration failed: $REG"; return; }
  V=""; for i in $(seq 1 100); do V="$(curl -gs "$B/act/schedules/$ID")"; [ "$(jfield "$V" "v.get('consecutiveFailures') or 0")" -ge 1 ] 2>/dev/null && break; sleep 0.3; done
  [ "$(jfield "$V" "v['lastOutcome']")" = "error" ] && ok "[$p] a target that hits the object cap while running records lastOutcome=error" \
    || bad "[$p] lastOutcome is '$(jfield "$V" "v.get('lastOutcome')")', want error (not skipped): $V"
  [ "$(jfield "$V" "v['lastError']['code']")" = "quota" ] && ok "[$p] lastError.code is quota" \
    || bad "[$p] lastError.code is '$(jfield "$V" "v.get('lastError')")', want quota: $V"
  [ "$(jfield "$V" "v['consecutiveFailures']")" -ge 1 ] 2>/dev/null && ok "[$p] the in-run quota counts as a failure" || bad "[$p] consecutiveFailures did not count: $V"
  # Control: the cap really stopped the target part-way.
  for i in $(seq 0 19); do C="$(curl -gs -o /dev/null -w '%{http_code}' "$B/act/qcap/o$i")"; [ "$C" = 200 ] && N=$((N+1)); done
  [ "$N" -ge "$MIN" ] && [ "$N" -lt 20 ] && ok "[$p] control: the cap stopped the target after $N of 20 objects" || bad "[$p] control: $N of 20 objects exist, the cap did not trigger"
  code "[$p] delete the capped schedule -> 204" 204 -X DELETE "$B/act/schedules/$ID"
}
say "restact#1002: an in-run object-cap quota is an error that counts (in-process)"
start_host RESTACT_QUOTA_OBJECTS=6 || exit 1
objcap_check "objcap" 1
say "restact#1002: an in-run object-cap quota is an error that counts (process isolation)"
start_host RESTACT_QUOTA_OBJECTS=6 RESTACT_ISOLATION=process || exit 1
objcap_check "objcap-isolation" 1

# A binary write is an object write (ADR-0157, restactd#1099): a verb subscription on the object's topic is
# delivered for it. The JSON write is the control that the subscription fires at all, so a missing delivery
# for the binary write cannot be a harness fault.
binsub_check() {
  local p="$1" REG ID C0 C1 C2 i
  bsub_count() { local c; c="$(curl -gs "$B/act/bsubt" | sed -n 's/.*"count":"\([0-9]*\)".*/\1/p')"; echo "${c:-0}"; }
  code "[$p] deploy bsubt:tick (action)" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$TICK" "$B/act/modules?verb=bsubt:tick&kind=action&lang=text/javascript&$WALL"
  code "[$p] PUT bsubw/1 (creates the topic object)" 201 -X PUT -H "$JA" -d '{"color":"red"}' "$B/act/bsubw/1"
  REG="$(curl -gs -X POST -H "$JA" -d '{"topic":"bsubw/1","target":"bsubt:tick"}' "$B/act/subscriptions")"
  ID="$(printf '%s' "$REG" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')"
  [ -n "$ID" ] && ok "[$p] subscription registered ($ID)" || { bad "[$p] subscription registration failed: $REG"; return; }
  code "[$p] control: a JSON PUT publishes onChange" 204 -X PUT -H "$JA" -d '{"color":"teal"}' "$B/act/bsubw/1"
  C0=0; for i in $(seq 1 60); do C0="$(bsub_count)"; [ "$C0" -ge 1 ] && break; sleep 0.25; done
  [ "$C0" -ge 1 ] && ok "[$p] control: the subscription fired for the JSON write (count=$C0)" || { bad "[$p] control: the subscription never fired for the JSON write"; return; }
  sleep 1.3   # beyond the default 1000ms min gap
  code "[$p] a binary PUT overwrites bsubw/1" 204 -X PUT -H 'Content-Type: image/png' --data-binary 'PNGDATA-bsub' "$B/act/bsubw/1"
  C1="$C0"; for i in $(seq 1 60); do C1="$(bsub_count)"; [ "$C1" -gt "$C0" ] && break; sleep 0.25; done
  [ "$C1" -gt "$C0" ] && ok "[$p] the subscription fired for the binary write ($C0 -> $C1)" || bad "[$p] the subscription did not fire for the binary write (count stays $C1)"
  # A binary write refused before it commits is not delivered.
  sleep 1.3
  code "[$p] a binary PUT with no Content-Type is refused (415)" 415 -X PUT -H 'Content-Type:' --data-binary 'PNGDATA-bsub' "$B/act/bsubw/1"
  sleep 2
  C2="$(bsub_count)"
  [ "$C2" = "$C1" ] && ok "[$p] the refused binary write was not delivered (count stays $C2)" || bad "[$p] the refused binary write was delivered ($C1 -> $C2)"
  code "[$p] delete the subscription -> 204" 204 -X DELETE "$B/act/subscriptions/$ID"
}
say "restactd#1099: a verb subscription is delivered for a binary write (in-process)"
start_host || exit 1
binsub_check "binsub"
say "restactd#1099: a verb subscription is delivered for a binary write (process isolation)"
start_host RESTACT_ISOLATION=process || exit 1
binsub_check "binsub-isolation"

# A firing claimed and still queued at a stop is lost (ADR-0045); the log says how many. With no authentication both
# schedules share one lane, so the second waits behind the slow one.
register_every_second() { curl -gs -X POST -H "$JA" -d "{\"target\":\"$1\",\"intervalSeconds\":1}" "$B/act/schedules" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p'; }
claimed() { local i; for i in $(seq 1 100); do curl -gs "$B/act/schedules/$1" | grep -q lastFiredAt && return 0; sleep 0.1; done; return 1; }
lost_firing_check() {
  local p="$1" ID; shift
  local QUEUED='schedule or subscription firing\(s\) claimed and waiting for their turn at the stop'
  local LOST='claimed schedule or subscription firing\(s\) had not started at the exit and will not run'
  code "[$p] deploy stopslow:run" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var t=Date.now(); while(Date.now()-t<10000){} return "s"; }' \
    "$B/act/modules?verb=stopslow:run&kind=action&lang=text/javascript&fuel=100000000000000&$WALL"
  code "[$p] deploy stopmark:run" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ obj.set("n","ran"); return "m"; }' \
    "$B/act/modules?verb=stopmark:run&kind=action&lang=text/javascript&$WALL"
  # One after the other: the second is registered once the first has taken the lane.
  ID="$(register_every_second stopslow:run)"
  claimed "$ID" && ok "[$p] the slow firing is claimed" || { bad "[$p] the slow schedule was never claimed"; return; }
  ID="$(register_every_second stopmark:run)"
  claimed "$ID" && ok "[$p] the second firing is claimed" || { bad "[$p] the second schedule was never claimed"; return; }
  code "[$p] control: it has not run at the stop" 404 "$B/act/stopmark"
  stop_host
  [ "$(grep -cE "(^|[^0-9])1 $QUEUED" "$LOG")" = 1 ] && ok "[$p] one warning at the signal counts the queued firing" || bad "[$p] no single warning at the signal counts the queued firing"
  [ "$(grep -cE "(^|[^0-9])1 $LOST" "$LOG")" = 1 ] && ok "[$p] one warning at the exit counts the lost firing" || bad "[$p] no single warning at the exit counts the lost firing"
  start_host_same "$@" RESTACT_DISABLE_SCHEDULES=1 || return
  code "[$p] the lost firing did not run" 404 "$B/act/stopmark"
  stop_host
  grep -qE "$QUEUED|$LOST" "$LOG" && bad "[$p] a stop with no queued firing warns about one" || ok "[$p] a stop with no queued firing logs neither line"
}
say "a stop counts the firings it loses (in-process)"
start_host || exit 1
lost_firing_check "lost-firing"
say "a stop counts the firings it loses (process isolation)"
start_host RESTACT_ISOLATION=process || exit 1
lost_firing_check "lost-firing-isolation" RESTACT_ISOLATION=process

# RESTACT_REGISTRATION_ALLOW is asked when a registration is created, never of one that already exists.
if command -v openssl >/dev/null 2>&1; then
  say "RESTACT_REGISTRATION_ALLOW: a restart under a narrower list keeps the old registrations"
  RSAID='registering schedules and subscriptions is limited to the accounts the operator allows (RESTACT_REGISTRATION_ALLOW)'
  AH="Authorization: Bearer $(mint alice)"
  rcount() { local c; c="$(curl -gs -H "$AH" "$B/act/npc" | sed -n 's/.*"count":"\([0-9]*\)".*/\1/p')"; echo "${c:-0}"; }
  climbed() { local from="$1" i; for i in $(seq 1 200); do [ "$(rcount)" -gt "$from" ] && return 0; sleep 0.1; done; return 1; }
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_REGISTRATION_ALLOW=sub:alice || exit 1
  code "[reg-allow] deploy npc:tick (alice)" 201 -X POST -H 'Content-Type: text/javascript' -H "$AH" \
    --data-binary "$TICK" "$B/act/modules?verb=npc:tick&kind=action&lang=text/javascript&$WALL"
  body "[reg-allow] an unlisted account is refused" "$RSAID" -X POST -H "$JA" -H "Authorization: Bearer $(mint bob)" \
    -d '{"target":"npc:tick","intervalSeconds":3600}' "$B/act/schedules"
  code "[reg-allow] alice creates the topic object" 201 -X PUT -H "$JA" -H "$AH" -d '{"color":"red"}' "$B/act/widget/9"
  SID="$(curl -gs -X POST -H "$JA" -H "$AH" -d '{"target":"npc:tick","intervalSeconds":1}' "$B/act/schedules" | jget id)"
  SUBID="$(curl -gs -X POST -H "$JA" -H "$AH" -d '{"topic":"widget/9","target":"npc:tick"}' "$B/act/subscriptions" | jget id)"
  [ -n "$SID" ] && [ -n "$SUBID" ] && ok "[reg-allow] alice registered both" || bad "[reg-allow] registration failed ($SID / $SUBID)"

  start_host_same RESTACT_JWT_SECRET="$SECRET" RESTACT_REGISTRATION_ALLOW=sub:carol || exit 1
  body "[reg-allow] alice may register no new schedule" "$RSAID" -X POST -H "$JA" -H "$AH" \
    -d '{"target":"npc:tick","intervalSeconds":3600}' "$B/act/schedules"
  body "[reg-allow] alice may register no new subscription" "$RSAID" -X POST -H "$JA" -H "$AH" \
    -d '{"topic":"widget/9","target":"npc:tick"}' "$B/act/subscriptions"
  climbed "$(rcount)" && ok "[reg-allow] the old schedule still fires" || bad "[reg-allow] the old schedule stopped firing"
  body "[reg-allow] alice lists the schedule" "$SID" -H "$AH" "$B/act/schedules"
  body "[reg-allow] alice reads the schedule" "$SID" -H "$AH" "$B/act/schedules/$SID"
  code "[reg-allow] alice deletes the schedule" 204 -X DELETE -H "$AH" "$B/act/schedules/$SID"
  sleep 1.5
  C0="$(rcount)"
  code "[reg-allow] write the topic" 204 -X PUT -H "$JA" -H "$AH" -d '{"color":"teal"}' "$B/act/widget/9"
  climbed "$C0" && ok "[reg-allow] the old subscription still fires" || bad "[reg-allow] the old subscription did not fire"
  body "[reg-allow] alice lists the subscription" "$SUBID" -H "$AH" "$B/act/subscriptions"
  body "[reg-allow] alice reads the subscription" "$SUBID" -H "$AH" "$B/act/subscriptions/$SUBID"
  code "[reg-allow] alice deletes the subscription" 204 -X DELETE -H "$AH" "$B/act/subscriptions/$SUBID"
else
  echo "  (skip) registration-allow cell: openssl unavailable"
fi

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
