#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
. "$(dirname "${BASH_SOURCE[0]}")/lib/pg-db.sh"
# Event replay stops at an authorization change (ADR-0158, restactd#1278).
#
# A reader who is revoked and re-granted must not replay what was published while they were out, and
# every authority change the host controls counts: the object's own `$policy`, a governing ancestor's
# `$policy` (changed, created or removed on the way), and a reown, online or offline. Under HS256 auth,
# once in-process and once under RESTACT_ISOLATION=process, each case asserts:
#   (1) the #78 scenario: a cursor resume (Last-Event-ID and ?after=) gets no event from the window,
#       exactly one `gap` frame with no `missed`, then the events after the restore; a cursorless
#       subscribe starts after the change with no gap;
#   (2) the inherited cases: an anchor's policy change, an intermediate ancestor's policy created and
#       removed;
#   (3) an online reown (POST /admin/reown) cuts replay the same way;
#   (4) the mark is invisible: it appears in no body, listing, meta facet or verb read, and neither a
#       PUT nor a verb can write it;
#   (5) a change the object does not depend on cuts nothing;
#   (6) with RESTACT_DURABLE_EVENTS=1 a mark written before a restart still withholds the persisted
#       events after it, an offline `restactd reown` on the stopped data directory does too, and a mark
#       from before a non-durable restart (a new epoch, a counter back at 0) never withholds new events;
#   (7) durable, then a boot without the log that changes a policy, then durable again: the resumed
#       log's earlier events are still withheld;
#   (8) deleting a marked anchor leaves a tombstone (ADR-0158 D4, ADR-0199): events published below it
#       on a path that held no stored object stop replaying once an object is created there, though the default
#       policy now lets anyone read it; a governed stored descendant refuses the delete (409); re-creating the path without
#       a policy does not lift it, an unmarked policy leaves none, the reserved key is unreachable and
#       unlisted, and it is swept only once no retained event at or under its path remains anywhere a boot
#       serves from: it survives a restart that retains the events, a boot without the log while the durable
#       log holds the subtree's events, and a small ring budget over a larger log; it is swept with events off.
#   (9) a write that changes a property a `prop:` matcher names in the object's own `$policy.read` is an
#       authorization change (ADR-0158 D11), by data-plane PUT and by a verb (under isolation: the worker's
#       pending mark replaced by the parent): replay from before is cut with a gap that has no `missed`, and a
#       restated value or an unnamed property cuts nothing.
#  (10) under isolation, a verb's events published while the topic's `$policy` changes are dropped by the
#       parent's republish and replaced by one gap with no `missed`; a run with no change delivers them. A
#       subscriber the change revoked is sent no gap at all.
#  (11) under isolation, a verb that changes a `prop:` property loses every event it published on the topic,
#       before or after its own commit, in favour of one gap for the new reader and nothing for a subscriber
#       who cannot read it; in-process the earlier event reached only its then reader. At atomic-invocation in-process
#       withholds the run's published events too, which wait for the commit.
#  (12) under isolation, a resume across runs that publish nothing gets no gap.
#  (13) control: a stream that keeps reading sees every event and no gap across a harmless policy edit.
#  (14) under isolation, a worker killed after it stored a pending mark, so with no reply, still has the mark
#       replaced by the parent: the object's later events are served.
#  (15) an ephemeral event (ADR-0233) published while a reader was out, or before a deletion, is never delivered
#       after the restore or the re-creation, and is never replayed; under isolation that holds for a run that the
#       change cuts across, and no gap says so.
#
# RESTACT_DATABASE_URL set (an admin URL on a PostgreSQL server): the same suite against the PostgreSQL
# backend, with a `--features postgres` host and a fresh database for every host start. It runs the matrix,
# the `prop:` cases, (10) and (15), in-process and under isolation; the cases about files in the data directory
# (tombstone sweeps, durable restarts, the offline reown) are filesystem-store cases and run only without it.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 408 a deploy-and-call (restact#342)
JA='Content-Type: application/json'
command -v openssl >/dev/null 2>&1 || { echo "skip: needs openssl to mint JWTs"; exit 0; }
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init replay-floor; LOG="$RUN_DIR/host.log"
PG_ADMIN_URL="${RESTACT_DATABASE_URL:-}"; PG_PREFIX=rf
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
SECRET="replay-floor-test-secret-$$-padding-to-32-bytes"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d - wanted $w, got $c"; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d - '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }
has()  { case "$3" in *"$2"*) ok "$1";; *) bad "$1 - wanted *$2* in: $(printf '%s' "$3" | tr '\n' '~' | cut -c1-400)";; esac; }
lacks(){ case "$3" in *"$2"*) bad "$1 - '$2' must not appear in: $(printf '%s' "$3" | tr '\n' '~' | cut -c1-400)";; *) ok "$1";; esac; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ));
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }
AH="Authorization: Bearer $(mint alice)"
BH="Authorization: Bearer $(mint bob)"
CH="Authorization: Bearer $(mint carol)"
OH="Authorization: Bearer $(mint op)"

# on_disk <text>: some file of the data directory holds text (a key of the filesystem store's index).
# The index log keeps a deleted path's lines until it folds (ADR-0218), so there only a live path counts.
on_disk() { grep -rlF --exclude=objects.log -- "$1" "$DATA" >/dev/null 2>&1 || listed "$1"; }
# listed <text>: a path the index log still lists holds the text.
# A missing log lists nothing, as the host reads it; a log that cannot be read fails the cell.
listed() {
  local answer
  answer=$(python3 -I - "$DATA/store/objects.log" "$1" <<'PY'
import json, sys
try:
    lines = open(sys.argv[1], "rb").read().split(b"\n")
except FileNotFoundError:
    sys.exit(print("no"))
json.loads(lines[0][9:])["format"]
live = set()
for line in lines[1:-1]:
    record = json.loads(line[9:])
    live |= set(record.get("add", []))
    live -= set(record.get("del", []))
print("yes" if any(sys.argv[2] in p for p in live) else "no")
PY
  )
  [ "$answer" = no ] && return 1
  [ "$answer" = yes ] || bad "cannot read the index log under $DATA"
}
# wait_gone <text>: the text leaves the data directory within 10 s (a boot sweep runs after the listener is up).
wait_gone() { for _ in $(seq 1 100); do on_disk "$1" || return 0; sleep 0.1; done; return 1; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   {
  local rc=$?; stop_host; test_host_kill_port
  pg_drop_db
  [ -n "$DATA" ] && rm -rf "$DATA"
  run_dir_finish "$rc"
}
trap cleanup EXIT

# start_host [KEY=VAL...] - a fresh data dir; KEEP_DATA=1 reuses the current one (a restart).
start_host() {
  stop_host
  local store
  if [ -n "$PG_ADMIN_URL" ]; then
    # The PostgreSQL backend keeps its state in the database, and the downgradeable TLS modes need the loopback opt-out.
    [ "${KEEP_DATA:-}" = 1 ] || pg_fresh_db || { bad "could not create a database"; return 1; }
    store=(RESTACT_DATABASE_URL="$PG_URL" RESTACT_PG_ALLOW_PLAINTEXT=1)
  else
    if [ "${KEEP_DATA:-}" != 1 ]; then
      [ -n "$DATA" ] && rm -rf "$DATA"
      DATA="$(mktemp -d "$RUN_DIR/data.XXXXXX")"
    fi
    store=(RESTACT_DATA_DIR="$DATA")
  fi
  # ADR-0113: an authenticated host defaults to strict binding; these fixtures use absent objects, so pin implicit.
  env RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 RESTACT_ADMIN_REOWN=sub:op \
    "${store[@]}" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >>"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# ---- helpers ----------------------------------------------------------------------------------

pol() { # <inherit 0|1> <read matcher>... -> a `$policy` body
  local inh="$1" r='' m; shift
  for m in "$@"; do r="$r\"$m\","; done
  printf '{"$policy":{%s"read":[%s],"write":["owner"],"delete":["owner"]}}' "$([ "$inh" = 1 ] && printf '"inherit":true,')" "${r%,}"
}
put() { # <header> <path> <body> -> http code
  curl -gs -o /dev/null -w '%{http_code}' -H "$1" -X PUT -H "$JA" -d "$3" "$B/act/$2"
}
# pub <header> <topic> <marker>: a verb publishes {"m": marker} on topic (the deployed rfp/{id}:pub).
pub() {
  curl -gs -o /dev/null -w '%{http_code}' -H "$1" -X POST -H "$JA" \
    -d "$(printf '{"t":"%s","n":"note","d":"{\\"m\\":\\"%s\\"}"}' "$2" "$3")" "$B/act/rfp/1:pub"
}
# sse <header> <topic> <cursor|-> <hdr|after>: the frames a subscriber gets in 3 s (the stream stays open).
sse() {
  local args=(-gsN --max-time 3 -H "$1" -H 'Accept: text/event-stream') uri="$B/act/$2"
  if [ "$3" != - ]; then
    if [ "$4" = after ]; then uri="$uri?after=$3"; else args+=(-H "Last-Event-ID: $3"); fi
  fi
  curl "${args[@]}" "$uri" 2>/dev/null || true
}
# idof <stream text> <marker>: the id of the frame whose data holds marker.
idof() { printf '%s' "$1" | awk -v m="$2" 'BEGIN{RS="";FS="\n"} index($0,m){for(i=1;i<=NF;i++) if($i ~ /^id: /){sub(/^id: /,"",$i); print $i; exit}}'; }
# pubid <header> <topic> <marker>: publish as the owner and return the event's id (read back before any later change).
pubid() { pub "$1" "$2" "$3" >/dev/null; idof "$(sse "$1" "$2" - hdr)" "$3"; }
gaps()  { printf '%s' "$1" | grep -c '^event: gap'; }
gap_has_missed() { printf '%s' "$1" | awk 'BEGIN{RS=""} /^event: gap/ && /missed/{f=1} END{exit !f}'; }
max_frame_id_below() { # <stream> <bound>: ok when no frame id is <= bound
  printf '%s' "$1" | awk -v b="$2" '/^id: /{ if ($2+0 <= b+0) bad=1 } END{exit bad}'
}

# resume <label> <stream> <sentinel> <secret>... : the replay assertions of ADR-0158 D1/D6.
resume() {
  local l="$1" out="$2" sent="$3" s; shift 3
  has "$l the event after the change arrives (the stream is live)" "$sent" "$out"
  for s in "$@"; do lacks "$l the pre-change event $s is not replayed" "$s" "$out"; done
  [ "$(gaps "$out")" = 1 ] && ok "$l exactly one gap frame" || bad "$l wanted one gap frame, got $(gaps "$out"): $(printf '%s' "$out" | tr '\n' '~' | cut -c1-300)"
  gap_has_missed "$out" && bad "$l the gap names no count (withheld events must not be counted)" || ok "$l the gap carries no missed"
}

matrix() {
  local p="$1" t out e0 e1 last x a m mx o other
  say "[$p] deploy the publisher verb"
  code "[$p] alice deploys rfp/{id}:pub" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"

  say "[$p] (1) the #78 scenario: narrow, publish, restore, resume"
  t="$p/r1"
  code "[$p] alice creates $t readable by bob" 201 "-H" "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob | sed 's/^{/{"k":"v",/')" "$B/act/$t"
  pubid "$AH" "$t" E0 >/dev/null
  e1="$(pubid "$AH" "$t" E1-before)"
  [ -n "$e1" ] && ok "[$p] the cursor event has an id ($e1)" || bad "[$p] no id for the cursor event"
  code "[$p] alice narrows to owner" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner)" "$B/act/$t"
  pub "$AH" "$t" E2-hidden-while-out >/dev/null
  last="$(pubid "$AH" "$t" E2b-hidden-while-out)"
  code "[$p] alice restores bob" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob)" "$B/act/$t"
  pub "$AH" "$t" E3-after >/dev/null
  out="$(sse "$BH" "$t" "$e1" hdr)"
  resume "[$p] Last-Event-ID" "$out" E3-after E2-hidden-while-out E2b-hidden-while-out
  max_frame_id_below "$(printf '%s' "$out" | grep -v '^id: $')" "$last" && ok "[$p] nothing at or below the floor" || bad "[$p] a frame at or below $last was replayed"
  out="$(sse "$BH" "$t" "$e1" after)"
  resume "[$p] ?after=" "$out" E3-after E2-hidden-while-out E2b-hidden-while-out
  out="$(sse "$BH" "$t" - hdr)"
  has "[$p] a fresh subscribe gets the live tail" E3-after "$out"
  lacks "[$p] a fresh subscribe replays nothing from before the change" E2-hidden-while-out "$out"
  lacks "[$p] ...nor the earlier history" E1-before "$out"
  [ "$(gaps "$out")" = 0 ] && ok "[$p] a fresh subscribe gets no gap" || bad "[$p] a fresh subscribe got a gap"

  say "[$p] (2) inherited: an anchor's change, an intermediate policy created and removed"
  a="$p/a"; x="$p/a/x"; m="$p/a/m"; mx="$p/a/m/x"
  code "[$p] anchor $a" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob)" "$B/act/$a"
  code "[$p] child $x (no policy)" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$x"
  e0="$(pubid "$AH" "$x" I0)"; pub "$AH" "$x" I1-secret >/dev/null
  code "[$p] alice changes the anchor's policy" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob sub:carol)" "$B/act/$a"
  pub "$AH" "$x" I3-after >/dev/null
  resume "[$p] anchor change" "$(sse "$BH" "$x" "$e0" hdr)" I3-after I1-secret
  # a change the object does not depend on cuts nothing
  e0="$(pubid "$AH" "$x" J0)"; pub "$AH" "$x" J1-kept >/dev/null
  other="$p/other"
  code "[$p] an unrelated anchor $other" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner)" "$B/act/$other"
  code "[$p] ...changes its policy" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob)" "$B/act/$other"
  pub "$AH" "$x" J2 >/dev/null
  out="$(sse "$BH" "$x" "$e0" hdr)"
  has "[$p] an unrelated change withholds nothing" J1-kept "$out"
  [ "$(gaps "$out")" = 0 ] && ok "[$p] ...and sends no gap" || bad "[$p] an unrelated change produced a gap"

  code "[$p] $mx under the anchor" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$mx"
  e0="$(pubid "$AH" "$mx" M0)"; pub "$AH" "$mx" M1-secret >/dev/null
  code "[$p] alice creates a policy on the intermediate $m" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob)" "$B/act/$m"
  pub "$AH" "$mx" M2-after >/dev/null
  resume "[$p] intermediate created" "$(sse "$BH" "$mx" "$e0" hdr)" M2-after M1-secret
  e0="$(pubid "$AH" "$mx" M3)"; pub "$AH" "$mx" M4-secret >/dev/null
  code "[$p] alice removes the intermediate policy" 204 -H "$AH" -X PUT -H "$JA" -d '{"$policy":null}' "$B/act/$m"
  pub "$AH" "$mx" M5-after >/dev/null
  resume "[$p] intermediate removed" "$(sse "$BH" "$mx" "$e0" hdr)" M5-after M4-secret

  say "[$p] (3) online reown cuts replay"
  o="$p/ro"
  code "[$p] alice creates $o readable by bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob | sed 's/^{/{"k":"v",/')" "$B/act/$o"
  e0="$(pubid "$AH" "$o" R0)"; pub "$AH" "$o" R1-secret >/dev/null
  code "[$p] the operator reowns $o to carol" 200 -H "$OH" -X POST -H "$JA" -d "{\"from\":\"alice\",\"to\":\"carol\",\"path\":\"$o\",\"subtree\":false,\"dryRun\":false}" "$B/admin/reown"
  pub "$CH" "$o" R3-after >/dev/null
  resume "[$p] reown" "$(sse "$BH" "$o" "$e0" hdr)" R3-after R1-secret
  out="$(sse "$BH" "$o" - hdr)"
  has "[$p] a fresh subscribe after the reown" R3-after "$out"
  lacks "[$p] ...replays nothing from before it" R1-secret "$out"
  [ "$(gaps "$out")" = 0 ] && ok "[$p] ...and gets no gap" || bad "[$p] a fresh subscribe got a gap"

  say "[$p] (4) the mark is invisible and unwritable (the cargo test proves it exists)"
  for u in "$t" "$t?meta=policy" "$t?meta=provenance" "?prefix=$p/"; do
    nbody "[$p] GET /act/$u shows no mark" replay-floor -H "$AH" "$B/act/$u"
  done
  code "[$p] a PUT naming \$replay-floor is 400" 400 -H "$AH" -X PUT -H "$JA" -d '{"$replay-floor":"x:0"}' "$B/act/$t"
  code "[$p] deploy $p/{id}:inspect" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var r={}; try{ r.shape=JSON.stringify(obj.shape()); }catch(e){ r.shape="ERR"; } try{ r.get=String(obj.get("$replay-floor")); }catch(e){ r.get="ERR"; } try{ obj.set("$replay-floor","x:0"); r.set="WROTE"; }catch(e){ r.set="REFUSED"; } return JSON.stringify(r); }' \
    "$B/act/modules?verb=$p/%7Bid%7D:inspect&kind=action&object=allow&lang=text/javascript&$WALL"
  out="$(curl -gs -H "$AH" -X POST -d x "$B/act/$t:inspect")"
  lacks "[$p] a verb's get/shape reveal no mark" replay-floor "$out"
  # The mark's value is "<epoch>:<seq>"; the name above would not appear in it.
  case "$out" in *'"get":"'[0-9a-z]*:[0-9]*'"'*) bad "[$p] a verb's get returned a mark-shaped value: $out";; *) ok "[$p] a verb's get returns no mark value";; esac
  has "[$p] a verb's set of the mark is refused" REFUSED "$out"
}


# A `prop:team` read gate: bob reads while the object's `team` is bob (ADR-0158 D11).
teamobj() { printf '{"team":"%s","note":"n0","$policy":{"read":["owner","prop:team"],"write":["owner"],"delete":["owner"]}}' "$1"; }

prop_cases() {
  local p="$1" t e0 out u
  say "[$p] (9) a write to a property a prop: matcher reads cuts replay (ADR-0158 D11)"
  code "[$p] deploy $p/{id}:setteam" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); obj.set(a.k, a.v); return "ok"; }' \
    "$B/act/modules?verb=$p/%7Bid%7D:setteam&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
  code "[$p] deploy rfp/{id}:pub" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"
  for u in put verb; do
    t="$p/pr-$u"
    code "[$p] $u: alice creates $t with team=bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(teamobj bob)" "$B/act/$t"
    e0="$(pubid "$AH" "$t" Z0)"; pub "$AH" "$t" Z1-secret >/dev/null
    if [ "$u" = put ]; then
      code "[$p] $u: alice sets team=carol" 204 -H "$AH" -X PUT -H "$JA" -d '{"team":"carol"}' "$B/act/$t"
    else
      code "[$p] $u: a verb sets team=carol" 200 -H "$AH" -X POST -H "$JA" -d '{"k":"team","v":"carol"}' "$B/act/$t:setteam"
    fi
    pub "$AH" "$t" Z2-hidden-while-out >/dev/null
    if [ "$u" = put ]; then
      code "[$p] $u: alice sets team=bob" 204 -H "$AH" -X PUT -H "$JA" -d '{"team":"bob"}' "$B/act/$t"
    else
      code "[$p] $u: a verb sets team=bob" 200 -H "$AH" -X POST -H "$JA" -d '{"k":"team","v":"bob"}' "$B/act/$t:setteam"
    fi
    pub "$AH" "$t" Z3-after >/dev/null
    out="$(sse "$BH" "$t" "$e0" hdr)"
    resume "[$p] $u: bob resumes" "$out" Z3-after Z1-secret Z2-hidden-while-out
  done
  say "[$p] (9) controls: a restated value and an unnamed property cut nothing"
  t="$p/pr-ctl"
  code "[$p] alice creates $t with team=bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(teamobj bob)" "$B/act/$t"
  e0="$(pubid "$AH" "$t" Y0)"; pub "$AH" "$t" Y1-kept >/dev/null
  code "[$p] a PUT restating team" 204 -H "$AH" -X PUT -H "$JA" -d '{"team":"bob"}' "$B/act/$t"
  code "[$p] a PUT of an unnamed property" 204 -H "$AH" -X PUT -H "$JA" -d '{"note":"n1"}' "$B/act/$t"
  code "[$p] a verb restating team" 200 -H "$AH" -X POST -H "$JA" -d '{"k":"team","v":"bob"}' "$B/act/$t:setteam"
  code "[$p] a verb writing an unnamed property" 200 -H "$AH" -X POST -H "$JA" -d '{"k":"note","v":"n2"}' "$B/act/$t:setteam"
  pub "$AH" "$t" Y2 >/dev/null
  out="$(sse "$BH" "$t" "$e0" hdr)"
  has "[$p] the earlier event still replays" Y1-kept "$out"
  [ "$(gaps "$out")" = 0 ] && ok "[$p] ...with no gap" || bad "[$p] a gap after writes that change no matcher input"
}

# With events off the worker publishes no lifecycle event, but a verb's prop: write must still leave a real
# mark (ADR-0158 D11): the worker reports what it stamped pending and the parent replaces it.
prop_events_off_cases() {
  local p="$1" env="$2" t="$1/pe-off"
  say "[$p] (9) with events off a verb's prop: write leaves a real mark, never pending"
  start_host $env RESTACT_DISABLE_EVENTS=1 || return
  code "[$p] (events off) deploy $p/{id}:setteam" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); obj.set(a.k, a.v); return "ok"; }' \
    "$B/act/modules?verb=$p/%7Bid%7D:setteam&kind=action&exec=public&object=allow&lang=text/javascript&$WALL"
  code "[$p] (events off) alice creates $t with team=bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(teamobj bob)" "$B/act/$t"
  code "[$p] (events off) a verb sets team=carol" 200 -H "$AH" -X POST -H "$JA" -d '{"k":"team","v":"carol"}' "$B/act/$t:setteam"
  on_disk '"pending' && bad "[$p] (events off) a pending mark was left" || ok "[$p] (events off) no pending mark is left"
}

# A worker killed after it stored a pending mark never replies, so the parent replaces the mark from the name the
# worker sent first (ADR-0158 D11); otherwise the object's events stay withheld from everyone.
lost_worker_mark_case() {
  local p="$1" t="$1/lk" rp w='' st out
  say "[$p] (14) a worker killed after it stored a mark leaves a real one"
  code "[$p] deploy $p/{id}:marklost" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ obj.setAt(i, "team", "carol"); while (true) {} }' \
    "$B/act/modules?verb=$p/%7Bid%7D:marklost&kind=action&exec=public&object=allow&lang=text/javascript&fuel=100000000000000&$WALL"
  code "[$p] alice creates $t with team=bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(teamobj bob)" "$B/act/$t"
  on_disk '"pending' && bad "[$p] control: a pending mark is stored before the run" || ok "[$p] control: no pending mark is stored before the run"
  curl -gs -m 60 -o /dev/null -w '%{http_code}' -H "$AH" -X POST -d "$t" "$B/act/$p/lk-inv:marklost" >"$RUN_DIR/marklost.out" 2>/dev/null &
  rp=$!
  for _ in $(seq 1 200); do on_disk '"pending' && { w="$(pgrep -P "$HOST" | head -1)"; break; }; sleep 0.1; done
  [ -n "$w" ] && ok "[$p] control: the worker stored its pending mark and still runs" || bad "[$p] control: no running worker with a stored pending mark"
  [ -n "$w" ] && kill -9 "$w"
  wait "$rp"; st="$(cat "$RUN_DIR/marklost.out")"
  [ "${st:-0}" -ge 500 ] && ok "[$p] control: the killed run answered an error ($st)" || bad "[$p] control: wanted a 5xx from the killed run, got '$st'"
  on_disk '"pending' && bad "[$p] the killed worker's pending mark was left" || ok "[$p] the parent replaced the killed worker's mark"
  pub "$AH" "$t" K1-after >/dev/null
  out="$(sse "$AH" "$t" - hdr)"
  has "[$p] the object's events are served again" K1-after "$out"
}

# A path under a marked anchor states no `$policy` here, so once the anchor is deleted its owner alone reads it.
tombstone_cases() {
  local p="$1" a x g e0 u ux out k
  say "[$p] (8) deleting a marked anchor leaves a tombstone"
  a="$p/ta"; x="$p/ta/x"; g="$p/ta/g"
  code "[$p] anchor $a" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob)" "$B/act/$a"
  code "[$p] child $g" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$g"
  code "[$p] the anchor still governs $g, so its delete is refused (ADR-0199)" 409 -H "$AH" -X DELETE "$B/act/$a"
  code "[$p] alice deletes the child" 204 -H "$AH" -X DELETE "$B/act/$g"
  # ADR-0158 D4 and ADR-0199: the tombstone covers a path below the anchor that holds no stored object at the
  # deletion and an object created there afterwards. With only the in-memory rings the created object's onCreate
  # (ADR-0143) cuts that replay too, so these cells pin the outcome; the durable cases below, whose creation the
  # log never records, are the ones only the tombstone passes. An unstored path has no topic to subscribe to
  # (404), so the cursor is an event id read on the anchor.
  e0="$(pubid "$AH" "$a" T-cursor)"; pub "$AH" "$x" T0 >/dev/null; pub "$AH" "$x" T1-secret >/dev/null
  [ -n "$e0" ] && ok "[$p] the cursor event has an id ($e0)" || bad "[$p] no id for the cursor event"
  code "[$p] alice deletes the anchor (nothing stored below it)" 204 -H "$AH" -X DELETE "$B/act/$a"
  on_disk "@replay-floor/$a" && ok "[$p] the deletion stored a tombstone" || bad "[$p] no @replay-floor/$a key in the data dir after deleting a marked anchor"
  code "[$p] alice creates $x below the deleted anchor" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$x"
  pub "$AH" "$x" T3-after >/dev/null
  out="$(sse "$AH" "$x" - hdr)"
  has "[$p] alice (its owner) gets the live tail" T3-after "$out"
  lacks "[$p] ...but nothing published before the deletion" T1-secret "$out"
  lacks "[$p] ...nor the older history" T0 "$out"
  [ "$(gaps "$out")" = 0 ] && ok "[$p] ...and no gap" || bad "[$p] a cursorless subscribe got a gap"
  for k in hdr after; do
    out="$(sse "$AH" "$x" "$e0" "$k")"
    has "[$p] alice's resume ($k) gets the live tail" T3-after "$out"
    lacks "[$p] ...but not the event published under the deleted anchor" T1-secret "$out"
    gap_has_missed "$out" && bad "[$p] a gap names no count (withheld events must not be counted)" || ok "[$p] ...and no gap carries missed"
  done

  say "[$p] (8) re-creating the path without a policy does not remove the tombstone"
  code "[$p] alice re-creates $a with no policy" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$a"
  on_disk "@replay-floor/$a" && ok "[$p] the tombstone is still stored" || bad "[$p] re-creating the path removed the tombstone"
  pub "$AH" "$x" T4-after >/dev/null
  out="$(sse "$AH" "$x" "$e0" hdr)"
  has "[$p] alice's resume after the re-creation gets the live tail" T4-after "$out"
  lacks "[$p] ...but replays nothing from before the deletion" T1-secret "$out"

  say "[$p] (8) deleting an unmarked policy leaves the object's own mark, which cuts nothing below it"
  u="$p/tu"; ux="$p/tu/x"
  code "[$p] $u with an unmarked policy" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob)" "$B/act/$u"
  code "[$p] child $ux" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$ux"
  e0="$(pubid "$AH" "$ux" U0)"; pub "$AH" "$ux" U1-kept >/dev/null
  code "[$p] alice deletes $u" 204 -H "$AH" -X DELETE "$B/act/$u"
  pub "$AH" "$ux" U2 >/dev/null
  on_disk "@replay-floor/$u" && ok "[$p] the object's own mark is left as the tombstone" || bad "[$p] the deletion lifted the object's own mark"
  code "[$p] $p/tn, which stores no policy and so no mark" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$p/tn"
  code "[$p] alice deletes $p/tn" 204 -H "$AH" -X DELETE "$B/act/$p/tn"
  on_disk "@replay-floor/$p/tn" && bad "[$p] an object without a mark left a tombstone" || ok "[$p] an object without a mark leaves none"
  out="$(sse "$AH" "$ux" "$e0" hdr)"
  has "[$p] its descendant's history replays" U1-kept "$out"
  [ "$(gaps "$out")" = 0 ] && ok "[$p] ...with no gap" || bad "[$p] a gap after an unmarked policy's deletion"

  say "[$p] (8) the reserved key is unreachable and unlisted (needs the tombstone above)"
  for k in GET PUT PATCH DELETE; do
    code "[$p] $k /act/@replay-floor/$a is 400" 400 -H "$AH" -X "$k" -H "$JA" -d '{"k":"v"}' "$B/act/@replay-floor/$a"
  done
  for k in "" "?prefix=@replay-floor/" "?prefix=$p/"; do
    nbody "[$p] GET /act$k lists no tombstone" replay-floor -H "$AH" "$B/act$k"
  done
  on_disk "@replay-floor/$a" && ok "[$p] the refused requests left the tombstone" || bad "[$p] the tombstone is gone or never existed"
}

durable_cases() {
  local p="$1" env="$2" t e1 out ctl cursor old
  say "[$p] (6) a durable log: a mark survives a restart and withholds the persisted events"
  start_host $env RESTACT_DURABLE_EVENTS=1 || return
  code "[$p] deploy the publisher" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"
  t="$p/d1"; ctl="$p/dctl"
  code "[$p] create $t" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob | sed 's/^{/{"k":"v",/')" "$B/act/$t"
  code "[$p] create the control $ctl (never changed)" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob | sed 's/^{/{"k":"v",/')" "$B/act/$ctl"
  e1="$(pubid "$AH" "$t" D1)"; cursor="$(pubid "$AH" "$ctl" C1)"; pub "$AH" "$ctl" C2-kept >/dev/null
  code "[$p] alice narrows" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner)" "$B/act/$t"
  pub "$AH" "$t" D2-secret >/dev/null
  code "[$p] alice restores" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob)" "$B/act/$t"
  KEEP_DATA=1 start_host $env RESTACT_DURABLE_EVENTS=1 || return
  out="$(sse "$BH" "$ctl" "$cursor" hdr)"
  has "[$p] control: the durable log replays after a restart (the log is live)" C2-kept "$out"
  pub "$AH" "$t" D3-after >/dev/null
  resume "[$p] after the restart" "$(sse "$BH" "$t" "$e1" hdr)" D3-after D2-secret

  say "[$p] (6) an offline restactd reown on the stopped data dir withholds the earlier events"
  e1="$(pubid "$AH" "$t" D4)"; pub "$AH" "$t" D5-secret >/dev/null
  stop_host
  if RESTACT_DATA_DIR="$DATA" RESTACT_JWT_SECRET="$SECRET" ./target/debug/restactd reown --from alice --to carol --path "$t" --yes >>"$LOG" 2>&1; then ok "[$p] offline reown ran"; else bad "[$p] offline reown failed (see $LOG)"; return; fi
  KEEP_DATA=1 start_host $env RESTACT_DURABLE_EVENTS=1 || return
  pub "$CH" "$t" D6-after >/dev/null
  resume "[$p] after the offline reown" "$(sse "$BH" "$t" "$e1" hdr)" D6-after D5-secret

  say "[$p] (6) without a durable log a restart is a new epoch: an old mark never withholds new events"
  start_host $env || return
  code "[$p] deploy the publisher" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"
  t="$p/n1"; old="$p/noise"
  code "[$p] create the noise topic" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$old"
  for i in 1 2 3 4 5 6 7 8; do pub "$AH" "$old" "noise$i" >/dev/null; done
  code "[$p] create $t with a policy (a mark at a high seq)" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob | sed 's/^{/{"k":"v",/')" "$B/act/$t"
  KEEP_DATA=1 start_host $env || return
  pub "$AH" "$t" N1-new >/dev/null
  out="$(sse "$BH" "$t" - hdr)"
  has "[$p] an event published after the restart is replayed (the old mark is another epoch)" N1-new "$out"
  [ "$(gaps "$out")" = 0 ] && ok "[$p] ...with no gap" || bad "[$p] a gap from a stale-epoch mark"

  durable_toggle_cases "$p" "$env"
  tombstone_durable_cases "$p" "$env"
  tombstone_budget_cases "$p" "$env"
  tombstone_nondurable_cases "$p" "$env"
  tombstone_events_off_cases "$p" "$env"
}


tombstone_durable_cases() {
  local p="$1" env="$2" a x e0 out b
  say "[$p] (8) a tombstone survives a restart that retains the events, and a restart that keeps no log keeps the logged epoch's"
  start_host $env RESTACT_DURABLE_EVENTS=1 || return
  code "[$p] deploy the publisher" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"
  a="$p/xa"; x="$p/xa/x"
  code "[$p] anchor $a" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob)" "$B/act/$a"
  # $x holds no stored object until after the deletion (ADR-0158 D4, ADR-0199); an unstored path
  # has no topic to subscribe to, so the cursor is read on the anchor.
  e0="$(pubid "$AH" "$a" X-cursor)"; pub "$AH" "$x" X0 >/dev/null; pub "$AH" "$x" X1-secret >/dev/null
  code "[$p] alice deletes the anchor" 204 -H "$AH" -X DELETE "$B/act/$a"
  on_disk "@replay-floor/$a" && ok "[$p] the tombstone is stored" || bad "[$p] no tombstone after deleting a marked anchor"
  KEEP_DATA=1 start_host $env RESTACT_DURABLE_EVENTS=1 || return
  sleep 1
  on_disk "@replay-floor/$a" && ok "[$p] a restart that retains the events keeps the tombstone (its epoch is current)" || bad "[$p] the boot sweep removed a live tombstone"
  # A boot that keeps no log never writes the log's epoch, so a later durable boot resumes it: the tombstone
  # of that epoch must survive, or the events it withheld are replayed to a reader the deletion admitted.
  KEEP_DATA=1 start_host $env || return
  sleep 2
  on_disk "@replay-floor/$a" && ok "[$p] a restart without the log keeps the tombstone of the epoch the log records" || bad "[$p] the boot sweep removed a tombstone whose epoch a durable boot resumes"
  # Created on a boot that keeps no log, so the durable log holds no onCreate (ADR-0143) to cut the earlier
  # events: on the durable boot below only the tombstone withholds them.
  code "[$p] (no log) alice creates $x below the deleted anchor" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$x"
  b="$p/xb"
  code "[$p] (no log) anchor $b" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob)" "$B/act/$b"
  code "[$p] (no log) alice deletes it" 204 -H "$AH" -X DELETE "$B/act/$b"
  on_disk "@replay-floor/$b" && ok "[$p] (no log) a tombstone of this boot's epoch is stored" || bad "[$p] (no log) no tombstone"
  KEEP_DATA=1 start_host $env || return
  wait_gone "@replay-floor/$b" && ok "[$p] the next boot sweeps it: that epoch is neither logged nor retained" || bad "[$p] the tombstone of an epoch nothing can resume is still in the data dir 10 s after boot"
  on_disk "@replay-floor/$a" && ok "[$p] ...and still keeps the logged epoch's" || bad "[$p] the sweep removed the logged epoch's tombstone"
  KEEP_DATA=1 start_host $env RESTACT_DURABLE_EVENTS=1 || return
  pub "$AH" "$x" X4-after >/dev/null
  out="$(sse "$AH" "$x" - hdr)"
  has "[$p] a third, durable boot: alice's fresh subscribe gets the live tail" X4-after "$out"
  lacks "[$p] ...and nothing the deleted anchor withheld (X1)" X1-secret "$out"
  lacks "[$p] ...nor the earlier X0" X0 "$out"
  resume "[$p] alice's resume on the third boot" "$(sse "$AH" "$x" "$e0" hdr)" X4-after X1-secret
  resume "[$p] alice's resume on the third boot (?after=)" "$(sse "$AH" "$x" "$e0" after)" X4-after X1-secret
  code "[$p] alice re-creates $a with no policy" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$a"
  pub "$AH" "$x" X5-after >/dev/null
  resume "[$p] re-creating the anchor's path does not lift the tombstone" "$(sse "$AH" "$x" "$e0" hdr)" X5-after X1-secret
}

# A durable boot whose ring budget is smaller than its log: the sweep counts the log's oldest event, so a
# later boot with the default budget cannot refill the rings below a removed tombstone.
tombstone_budget_cases() {
  local p="$1" env="$2" a x out
  say "[$p] (8) a tombstone is kept while the durable log, not only the rings, holds an event it withholds"
  start_host $env RESTACT_DURABLE_EVENTS=1 RESTACT_EVENT_TOTAL_MAX_BYTES=4000 || return
  code "[$p] deploy the publisher" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"
  a="$p/ba"; x="$p/ba/x"
  code "[$p] anchor $a" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob)" "$B/act/$a"
  # $x holds no stored object until after the deletion (ADR-0158 D4, ADR-0199).
  pub "$AH" "$x" B0 >/dev/null; pub "$AH" "$x" B1-secret >/dev/null
  code "[$p] alice deletes the anchor" 204 -H "$AH" -X DELETE "$B/act/$a"
  code "[$p] noise topic" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$p/bnoise"
  for i in $(seq 1 40); do pub "$AH" "$p/bnoise" "n$i" >/dev/null; done
  # A sweepable tombstone that sorts after $a's, made on a boot that keeps no log: once the small-budget boot has
  # swept it, that boot's sweep has passed $a.
  KEEP_DATA=1 start_host $env || return
  # Created where the log records no onCreate (ADR-0143), so only the tombstone withholds B0 and B1 later.
  code "[$p] (no log) alice creates $x below the deleted anchor" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$x"
  code "[$p] (no log) anchor $p/bz" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob)" "$B/act/$p/bz"
  code "[$p] (no log) alice deletes it" 204 -H "$AH" -X DELETE "$B/act/$p/bz"
  KEEP_DATA=1 start_host $env RESTACT_DURABLE_EVENTS=1 RESTACT_EVENT_TOTAL_MAX_BYTES=4000 || return
  wait_gone "@replay-floor/$p/bz" && ok "[$p] the small-budget boot's sweep ran (the sibling tombstone is gone)" || bad "[$p] the boot sweep never removed the sibling tombstone"
  on_disk "@replay-floor/$a" && ok "[$p] the small-budget boot keeps the tombstone" || bad "[$p] the sweep read only the rings and removed a tombstone the log still needs"
  KEEP_DATA=1 start_host $env RESTACT_DURABLE_EVENTS=1 || return
  pub "$AH" "$x" B3-after >/dev/null
  out="$(sse "$AH" "$x" - hdr)"
  has "[$p] a default-budget boot: alice's fresh subscribe gets the live tail" B3-after "$out"
  lacks "[$p] ...and nothing the deleted anchor withheld" B1-secret "$out"
}

# A durable log's events outlive the boots that keep no log: a tombstone written on one such boot, then
# swept by the next, would let a later durable boot replay what it withheld.
tombstone_nondurable_cases() {
  local p="$1" env="$2" a x e0 out
  say "[$p] (8) durable, then two boots without the log: the deleted anchor's tombstone stays while the log holds its subtree's events"
  start_host $env RESTACT_DURABLE_EVENTS=1 || return
  code "[$p] deploy the publisher" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"
  a="$p/na"; x="$p/na/x"
  code "[$p] anchor $a" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob)" "$B/act/$a"
  # $x holds no stored object until after the deletion (ADR-0158 D4, ADR-0199); the cursor is
  # read on the anchor, since an unstored path has no topic to subscribe to.
  e0="$(pubid "$AH" "$a" N-cursor)"; pub "$AH" "$x" N0 >/dev/null; pub "$AH" "$x" N1-secret >/dev/null
  KEEP_DATA=1 start_host $env || return
  code "[$p] (no log) alice deletes the anchor" 204 -H "$AH" -X DELETE "$B/act/$a"
  code "[$p] (no log) alice creates $x below the deleted anchor" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$x"
  on_disk "@replay-floor/$a" && ok "[$p] (no log) the tombstone is stored" || bad "[$p] (no log) no tombstone"
  # A sweepable sibling: once the next boot has removed it, that boot's sweep has run.
  code "[$p] (no log) anchor $p/nz" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob)" "$B/act/$p/nz"
  code "[$p] (no log) alice deletes it" 204 -H "$AH" -X DELETE "$B/act/$p/nz"
  KEEP_DATA=1 start_host $env || return
  wait_gone "@replay-floor/$p/nz" && ok "[$p] the second boot's sweep ran (the sibling tombstone is gone)" || bad "[$p] the boot sweep never removed the sibling tombstone"
  on_disk "@replay-floor/$a" && ok "[$p] a second boot without the log keeps it (the log holds events under the path)" || bad "[$p] the boot sweep removed a tombstone whose subtree the durable log still holds"
  KEEP_DATA=1 start_host $env RESTACT_DURABLE_EVENTS=1 || return
  pub "$AH" "$x" N3-after >/dev/null
  out="$(sse "$AH" "$x" - hdr)"
  has "[$p] the durable boot: alice's fresh subscribe gets the live tail" N3-after "$out"
  lacks "[$p] ...and nothing the deleted anchor withheld (N1)" N1-secret "$out"
  lacks "[$p] ...nor the earlier N0" N0 "$out"
  resume "[$p] alice's resume on the durable boot" "$(sse "$AH" "$x" "$e0" hdr)" N3-after N1-secret
}

# With events off nothing is published, so a delete's tombstone has no event to withhold and the next sweep
# removes it; otherwise a writer could grow the store by creating and deleting a marked anchor in a loop.
tombstone_events_off_cases() {
  local p="$1" env="$2" a i
  say "[$p] (8) with events off a deleted anchor's tombstone is swept: the store does not grow with create/delete cycles"
  start_host $env RESTACT_DISABLE_EVENTS=1 || return
  for i in 1 2 3; do
    a="$p/oa$i"
    code "[$p] (events off) anchor $a" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 1 owner sub:bob)" "$B/act/$a"
    code "[$p] (events off) alice deletes it" 204 -H "$AH" -X DELETE "$B/act/$a"
  done
  on_disk "@replay-floor/$p/oa1" && ok "[$p] (events off) the tombstones are stored" || bad "[$p] (events off) no tombstone"
  KEEP_DATA=1 start_host $env RESTACT_DISABLE_EVENTS=1 || return
  for i in 1 2 3; do
    wait_gone "@replay-floor/$p/oa$i" && ok "[$p] (events off) the next boot sweeps oa$i" || bad "[$p] (events off) the tombstone of oa$i is still stored 10 s after boot"
  done
}

durable_toggle_cases() {
  local p="$1" env="$2" t e1 out
  say "[$p] (7) durable, then a boot without the log that widens read, then durable again"
  start_host $env RESTACT_DURABLE_EVENTS=1 || return
  code "[$p] deploy the publisher" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"
  t="$p/tg1"
  code "[$p] create $t readable by alice only" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner | sed 's/^{/{"k":"v",/')" "$B/act/$t"
  e1="$(pubid "$AH" "$t" G1)"; pub "$AH" "$t" G2-secret >/dev/null
  KEEP_DATA=1 start_host $env || return
  code "[$p] with the log off, alice widens read to bob" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob)" "$B/act/$t"
  KEEP_DATA=1 start_host $env RESTACT_DURABLE_EVENTS=1 || return
  pub "$AH" "$t" G3-after >/dev/null
  out="$(sse "$BH" "$t" - hdr)"
  has "[$p] a fresh subscribe gets the live tail" G3-after "$out"
  lacks "[$p] ...and nothing the resumed log held from before the change" G2-secret "$out"
  resume "[$p] after the toggle" "$(sse "$BH" "$t" "$e1" hdr)" G3-after G2-secret
}

# (10) Under process isolation the parent republishes a worker's events after the run (ADR-0158 D8): a topic
# whose authorization floor reached the dispatch mark while the worker ran loses them, and its subscriber gets
# a gap. The verb publishes, then spins for the given milliseconds; the policy change lands well inside that
# window (a worker reads the store as it was at spawn, so it cannot be released by a write).
late_cases() {
  local p="$1" t out f vp sp
  say "[$p] (10) a verb's events published while the topic's policy changes are replaced by a gap"
  code "[$p] alice deploys rfp/{id}:late" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); var s = Date.now(); while (Date.now() - s < a.s) {} return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:late&event=allow&kind=action&lang=text/javascript&exec=public&fuel=100000000000&$WALL"
  f="$(mktemp "$RUN_DIR/late.XXXXXX")"
  late_body() { printf '{"t":"%s","n":"note","d":"{\\"m\\":\\"%s\\"}","s":%s}' "$1" "$2" "$3"; }

  # control: no policy change during the run, so the verb's event is delivered and no gap is sent
  t="$p/lv0"
  code "[$p] $t readable by bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob | sed 's/^{/{"k":"v",/')" "$B/act/$t"
  curl -gsN --max-time 6 -H "$BH" -H 'Accept: text/event-stream' "$B/act/$t" >"$f" 2>/dev/null &
  sp=$!
  sleep 1
  code "[$p] the verb runs (control)" 200 -H "$AH" -X POST -H "$JA" -d "$(late_body "$t" LC-live 0)" "$B/act/rfp/lc0:late"
  wait "$sp" 2>/dev/null
  out="$(cat "$f")"
  has "[$p] with no change during the run the verb's event is delivered" LC-live "$out"
  [ "$(gaps "$out")" = 0 ] && ok "[$p] ...with no gap" || bad "[$p] a run with no policy change produced a gap"

  # the race: the policy change commits while the worker spins
  t="$p/lv1"
  code "[$p] $t readable by bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob | sed 's/^{/{"k":"v",/')" "$B/act/$t"
  curl -gsN --max-time 14 -H "$BH" -H 'Accept: text/event-stream' "$B/act/$t" >"$f" 2>/dev/null &
  sp=$!
  sleep 1
  curl -gs -o /dev/null -w '%{http_code}' -H "$AH" -X POST -H "$JA" -d "$(late_body "$t" LV-hidden 6000)" "$B/act/rfp/lc1:late" >"$f.code" &
  vp=$!
  sleep 1.5
  code "[$p] alice changes $t's policy while the verb runs" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob sub:carol)" "$B/act/$t"
  wait "$vp" 2>/dev/null; wait "$sp" 2>/dev/null
  [ "$(cat "$f.code")" = 200 ] && ok "[$p] the verb ran to completion across the change" || bad "[$p] the held verb call answered $(cat "$f.code")"
  out="$(cat "$f")"
  has "[$p] the stream was live across the change (its own onChange arrived)" onChange "$out"
  lacks "[$p] the subscriber is not given the verb's event" LV-hidden "$out"
  [ "$(gaps "$out")" = 1 ] && ok "[$p] ...it gets exactly one gap instead" || bad "[$p] wanted one gap frame, got $(gaps "$out"): $(printf '%s' "$out" | tr '\n' '~' | cut -c1-300)"
  gap_has_missed "$out" && bad "[$p] the gap names no count" || ok "[$p] the gap carries no missed"

  # a subscriber the change revokes is sent nothing for the dropped run, where a reader is sent the gap
  t="$p/lv2"
  code "[$p] $t readable by bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob | sed 's/^{/{"k":"v",/')" "$B/act/$t"
  curl -gsN --max-time 14 -H "$BH" -H 'Accept: text/event-stream' "$B/act/$t" >"$f" 2>/dev/null &
  sp=$!
  curl -gsN --max-time 14 -H "$AH" -H 'Accept: text/event-stream' "$B/act/$t" >"$f.owner" 2>/dev/null &
  op=$!
  sleep 1
  curl -gs -o /dev/null -w '%{http_code}' -H "$AH" -X POST -H "$JA" -d "$(late_body "$t" LV-revoked 6000)" "$B/act/rfp/lc2:late" >"$f.code" &
  vp=$!
  sleep 1.5
  code "[$p] alice revokes bob from $t while the verb runs" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner)" "$B/act/$t"
  wait "$vp" 2>/dev/null; wait "$sp" 2>/dev/null; wait "$op" 2>/dev/null
  out="$(cat "$f.owner")"
  [ "$(gaps "$out")" = 1 ] && ok "[$p] the owner's stream gets the one gap (the run's events were dropped)" || bad "[$p] wanted one gap on the owner's stream, got $(gaps "$out"): $(printf '%s' "$out" | tr '\n' '~' | cut -c1-300)"
  out="$(cat "$f")"
  lacks "[$p] the revoked subscriber is not given the verb's event" LV-revoked "$out"
  [ "$(gaps "$out")" = 0 ] && ok "[$p] ...nor a gap" || bad "[$p] a subscriber who cannot read the topic was sent a gap: $(printf '%s' "$out" | tr '\n' '~' | cut -c1-300)"
  rm -f "$f" "$f.code" "$f.owner"
}

# (11) A verb that changes a property a `prop:` matcher reads while it runs. Under isolation the parent cannot
# tell what the run published before or after its own commit (the worker reads the store as of the spawn), so it
# drops every event the run published on the topic and the new reader gets one gap. In-process the verb's
# earlier event reached only the reader the topic had then, except at atomic-invocation, where the events wait for
# the commit and are withheld like an isolated run's. `mode` is inproc, held (in-process at that level) or iso; the verb spins between its
# publish and its commit so an in-process stream's gate runs first.
own_commit_cases() {
  local p="$1" mode="$2" t out f cp bp vp e0
  say "[$p] (11) a verb's event published before or after its own authorization commit"
  code "[$p] alice deploys rfp/{id}:pub" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"
  code "[$p] alice deploys $p/{id}:planset" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, "note", a.d); var s = Date.now(); while (Date.now() - s < 1500) {} obj.set("team", a.v); return "ok"; }' \
    "$B/act/modules?verb=$p/%7Bid%7D:planset&event=allow&kind=action&lang=text/javascript&exec=public&object=allow&fuel=100000000000&$WALL"
  code "[$p] alice deploys $p/{id}:setpub" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); obj.set("team", a.v); publish(a.t, "note", a.d); return "ok"; }' \
    "$B/act/modules?verb=$p/%7Bid%7D:setpub&event=allow&kind=action&lang=text/javascript&exec=public&object=allow&$WALL"
  f="$(mktemp "$RUN_DIR/own.XXXXXX")"

  # before: the event is published while bob may read the topic, then the run's commit hands it to carol
  t="$p/oc1"
  code "[$p] $t created with team=carol" 201 -H "$AH" -X PUT -H "$JA" -d "$(teamobj carol)" "$B/act/$t"
  e0="$(pubid "$AH" "$t" OC0)"
  curl -gsN --max-time 14 -H "$CH" -H 'Accept: text/event-stream' "$B/act/$t" >"$f.carol" 2>/dev/null &
  cp=$!
  sleep 1
  code "[$p] alice hands $t to bob" 204 -H "$AH" -X PUT -H "$JA" -d '{"team":"bob"}' "$B/act/$t"
  curl -gsN --max-time 14 -H "$BH" -H 'Accept: text/event-stream' "$B/act/$t" >"$f.bob" 2>/dev/null &
  bp=$!
  sleep 1
  curl -gs -o /dev/null -w '%{http_code}' -H "$AH" -X POST -H "$JA" -d '{"t":"'"$t"'","d":"{\"m\":\"PLAN-FOR-BOB\"}","v":"carol"}' "$B/act/$t:planset" >"$f.code"
  [ "$(cat "$f.code")" = 200 ] && ok "[$p] the verb ran and handed $t to carol" || bad "[$p] the verb answered $(cat "$f.code")"
  pub "$AH" "$t" CTRL-pub-after >/dev/null
  wait "$cp" 2>/dev/null; wait "$bp" 2>/dev/null
  out="$(cat "$f.carol")"
  has "[$p] carol's stream was live across the run (a later publish arrived)" CTRL-pub-after "$out"
  lacks "[$p] carol is never given the event published while the topic was bob's" PLAN-FOR-BOB "$out"
  if [ "$mode" != inproc ]; then
    [ "$(gaps "$out")" = 1 ] && ok "[$p] carol gets exactly one gap instead" || bad "[$p] wanted one gap on carol's stream, got $(gaps "$out"): $(printf '%s' "$out" | tr '\n' '~' | cut -c1-300)"
    [ "$mode" = held ] || lacks "[$p] the run's own onChange is dropped with the rest of its events" 'event: onChange' "$out"
  fi
  out="$(cat "$f.bob")"
  if [ "$mode" != inproc ]; then
    lacks "[$p] bob, who cannot read the topic now, is given nothing" PLAN-FOR-BOB "$out"
    [ "$(gaps "$out")" = 0 ] && ok "[$p] ...no gap either" || bad "[$p] a subscriber who cannot read the topic was sent a gap: $(printf '%s' "$out" | tr '\n' '~' | cut -c1-300)"
  else
    has "[$p] bob, who could read the topic then, was given the event (control)" PLAN-FOR-BOB "$out"
  fi
  out="$(sse "$CH" "$t" "$e0" hdr)"
  resume "[$p] carol resumes" "$out" CTRL-pub-after PLAN-FOR-BOB

  # after: the event is published after the run's own commit, so a capture point could not tell it from a late one
  t="$p/oc2"
  code "[$p] $t created with team=carol" 201 -H "$AH" -X PUT -H "$JA" -d "$(teamobj carol)" "$B/act/$t"
  curl -gsN --max-time 9 -H "$CH" -H 'Accept: text/event-stream' "$B/act/$t" >"$f.carol" 2>/dev/null &
  cp=$!
  sleep 1
  code "[$p] alice hands $t to bob" 204 -H "$AH" -X PUT -H "$JA" -d '{"team":"bob"}' "$B/act/$t"
  code "[$p] a verb hands $t to carol and then publishes" 200 -H "$AH" -X POST -H "$JA" -d '{"t":"'"$t"'","d":"{\"m\":\"AFTER-THE-COMMIT\"}","v":"carol"}' "$B/act/$t:setpub"
  pub "$AH" "$t" CTRL-pub-later >/dev/null
  wait "$cp" 2>/dev/null
  out="$(cat "$f.carol")"
  has "[$p] carol's stream was live across the run (a later publish arrived)" CTRL-pub-later "$out"
  if [ "$mode" != inproc ]; then
    lacks "[$p] an event the run published after its own commit is dropped too" AFTER-THE-COMMIT "$out"
    [ "$(gaps "$out")" = 1 ] && ok "[$p] ...and carol gets one gap" || bad "[$p] wanted one gap on carol's stream, got $(gaps "$out"): $(printf '%s' "$out" | tr '\n' '~' | cut -c1-300)"
  fi
  rm -f "$f" "$f.code" "$f.carol" "$f.bob"
}

# (12) Under isolation a run that publishes nothing still takes a dispatch value from the event sequence. A
# subscriber resuming across such runs sees the next event with no gap: the values no event used are not events
# the log lost.
quiet_runs_case() {
  local p="$1" t e1 i out
  say "[$p] (12) a resume across isolated runs that publish nothing gets no gap"
  code "[$p] alice deploys rfp/{id}:pub" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"
  code "[$p] alice deploys rfp/{id}:nop" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:nop&kind=action&lang=text/javascript&exec=public&$WALL"
  t="$p/qr"
  code "[$p] alice creates $t" 201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$t"
  e1="$(pubid "$AH" "$t" QR1)"
  [ -n "$e1" ] && ok "[$p] the cursor event has an id ($e1)" || bad "[$p] no id for the cursor event"
  for i in 1 2 3; do
    code "[$p] a run that publishes nothing ($i)" 200 -H "$AH" -X POST -H "$JA" -d '{}' "$B/act/rfp/qr$i:nop"
  done
  pub "$AH" "$t" QR2 >/dev/null
  out="$(sse "$AH" "$t" "$e1" hdr)"
  has "[$p] the next event is replayed" QR2 "$out"
  [ "$(gaps "$out")" = 0 ] && ok "[$p] ...with no gap" || bad "[$p] a resume across quiet runs got a gap: $(printf '%s' "$out" | tr '\n' '~' | cut -c1-300)"
}

# (13) Control: a stream that keeps reading sees every event and no gap across a harmless policy edit, so
# holding delivery to the floor never withholds from a subscriber that is not behind a change.
live_control_case() {
  local p="$1" t f bp out
  say "[$p] (13) a stream that keeps up loses nothing across a harmless policy edit"
  code "[$p] alice deploys rfp/{id}:pub" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:pub&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"
  t="$p/lc"
  code "[$p] $t created readable by bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob)" "$B/act/$t"
  f="$(mktemp "$RUN_DIR/lc.XXXXXX")"
  curl -gsN --max-time 8 -D "$f.hdr" -H "$BH" -H 'Accept: text/event-stream' "$B/act/$t" >"$f" 2>/dev/null &
  bp=$!
  # The response head is sent once the subscription is live, so a publish after it cannot miss the stream.
  for _ in $(seq 1 100); do grep -q '^HTTP/' "$f.hdr" 2>/dev/null && break; sleep 0.1; done
  code "[$p] a verb publishes before the edit" 200 -H "$AH" -X POST -H "$JA" -d '{"t":"'"$t"'","n":"note","d":"{\"m\":\"LC-BEFORE\"}"}' "$B/act/rfp/1:pub"
  sleep 1
  code "[$p] alice adds a reader (a harmless edit)" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob sub:carol)" "$B/act/$t"
  sleep 1
  code "[$p] a verb publishes after the edit" 200 -H "$AH" -X POST -H "$JA" -d '{"t":"'"$t"'","n":"note","d":"{\"m\":\"LC-AFTER\"}"}' "$B/act/rfp/1:pub"
  wait "$bp" 2>/dev/null
  out="$(cat "$f")"; rm -f "$f" "$f.hdr"
  has "[$p] the event before the edit is delivered" LC-BEFORE "$out"
  has "[$p] the edit's own onChange is delivered" 'event: onChange' "$out"
  has "[$p] the event after the edit is delivered" LC-AFTER "$out"
  [ "$(gaps "$out")" = 0 ] && ok "[$p] no gap for a stream that kept up" || bad "[$p] a stream that kept up was sent a gap: $(printf '%s' "$out" | tr '\n' '~' | cut -c1-300)"
}

# --- (15) ephemeral events (ADR-0233) ---
eph_open() { # <header> <topic> <file>: an open stream that asked for them; its pid is added to EPIDS
  curl -gsN --max-time 90 -D "$3.hdr" -H "$1" -H 'Accept: text/event-stream' "$B/act/$2?ephemeral=1" >"$3" 2>/dev/null &
  EPIDS="$EPIDS $!"
  # The response head is sent once the stream is subscribed.
  for _ in $(seq 1 100); do grep -q '^HTTP/' "$3.hdr" 2>/dev/null && return; sleep 0.1; done
  bad "a stream on $2 did not open"
}
heard() { for _ in $(seq 1 150); do grep -qF "$2" "$1" && return 0; sleep 0.1; done; return 1; } # <file> <marker>
arrives() { heard "$2" "$3" && ok "$1" || bad "$1 - $3 did not arrive in: $(tr '\n' '~' <"$2" | cut -c1-400)"; }
sig() { # <label> <topic> <marker>: alice's verb sends one
  code "$1" 200 -H "$AH" -X POST -H "$JA" -d '{"t":"'"$2"'","d":"{\"m\":\"'"$3"'\"}"}' "$B/act/rfp/1:sig"
}
ephemeral_cases() { # <label> inproc|iso
  local p="$1" mode="$2" t o f e0 m out change vp pid
  say "[$p] (15) an ephemeral event meets the same two floors and causes no gap"
  EPIDS=
  code "[$p] alice deploys rfp/{id}:sig" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ var a = JSON.parse(i); publishEphemeral(a.t, "typing", a.d); return "ok"; }' \
    "$B/act/modules?verb=rfp/%7Bid%7D:sig&event=allow&kind=action&lang=text/javascript&exec=public&$WALL"
  f="$(mktemp "$RUN_DIR/eph.XXXXXX")"

  t="$p/ep1"
  code "[$p] $t readable by bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob)" "$B/act/$t"
  e0="$(pubid "$AH" "$t" EP-KEPT0)"
  eph_open "$BH" "$t" "$f.bob"; eph_open "$AH" "$t" "$f.alice"
  sig "[$p] one while bob may read" "$t" EP-OPEN
  arrives "[$p] control: bob gets it" "$f.bob" EP-OPEN
  code "[$p] alice narrows $t to herself" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner)" "$B/act/$t"
  sig "[$p] one while bob may not" "$t" EP-HIDDEN
  arrives "[$p] the owner's stream gets it (so it was sent)" "$f.alice" EP-HIDDEN
  code "[$p] alice restores bob" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob)" "$B/act/$t"
  sig "[$p] one after the restore" "$t" EP-AFTER
  arrives "[$p] bob's stream is live after the restore" "$f.bob" EP-AFTER
  lacks "[$p] and never got the one from between" EP-HIDDEN "$(cat "$f.bob")"
  pub "$AH" "$t" EP-KEPT1 >/dev/null
  out="$(sse "$BH" "$t?ephemeral=1" "$e0" hdr)"
  has "[$p] a resume gets the kept event after the restore" EP-KEPT1 "$out"
  for m in EP-OPEN EP-HIDDEN EP-AFTER; do lacks "[$p] a resume gets no ephemeral event ($m)" "$m" "$out"; done

  code "[$p] alice deletes $t" 204 -H "$AH" -X DELETE "$B/act/$t"
  code "[$p] and creates it again" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob)" "$B/act/$t"
  eph_open "$BH" "$t" "$f.new"
  sig "[$p] one on the new object" "$t" EP-NEW
  arrives "[$p] a stream on the new object gets it" "$f.new" EP-NEW
  for m in EP-OPEN EP-HIDDEN EP-AFTER; do lacks "[$p] and nothing of the deleted one ($m)" "$m" "$(cat "$f.new")"; done

  # Under isolation the server sends a run's events when the run ends, so a change can fall between the call and the send.
  if [ "$mode" = iso ]; then
    code "[$p] alice deploys rfp/{id}:sighold" 201 -H "$AH" -X POST -H 'Content-Type: text/javascript' \
      --data-binary 'function invoke(i){ var a = JSON.parse(i); publishEphemeral(a.t, "typing", a.d); publishEphemeral(a.o, "typing", a.d); obj.setAt(a.f, "at", "called"); var s = Date.now(); while (Date.now() - s < 8000) {} return "ok"; }' \
      "$B/act/modules?verb=rfp/%7Bid%7D:sighold&event=allow&kind=action&lang=text/javascript&exec=public&object=allow&fuel=100000000000&$WALL"
    for change in policy delete; do
      t="$p/ep-$change"; o="$t-other"
      code "[$p] $t readable by bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob)" "$B/act/$t"
      code "[$p] $o readable by bob" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob)" "$B/act/$o"
      code "[$p] the verb's flag object" 201 -H "$AH" -X PUT -H "$JA" -d '{"at":"no"}' "$B/act/$t-flag"
      [ "$change" = policy ] && eph_open "$BH" "$t" "$f.$change"
      eph_open "$BH" "$o" "$f.$change.other"
      : >"$f.code"
      curl -gs -o /dev/null -w '%{http_code}' -H "$AH" -X POST -H "$JA" \
        -d '{"t":"'"$t"'","o":"'"$o"'","f":"'"$t-flag"'","d":"{\"m\":\"EP-ACROSS\"}"}' "$B/act/rfp/1:sighold" >"$f.code" &
      vp=$!
      for _ in $(seq 1 200); do case "$(curl -gs -H "$AH" "$B/act/$t-flag")" in *called*) break;; esac; sleep 0.05; done
      if [ "$change" = policy ]; then
        code "[$p] $t gets one more reader during the run" 204 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob sub:carol)" "$B/act/$t"
      else
        code "[$p] $t deleted during the run" 204 -H "$AH" -X DELETE "$B/act/$t"
        code "[$p] and created again" 201 -H "$AH" -X PUT -H "$JA" -d "$(pol 0 owner sub:bob)" "$B/act/$t"
        eph_open "$BH" "$t" "$f.$change"
      fi
      case "$(curl -gs -H "$AH" "$B/act/$t-flag")" in *called*) ok "[$p] the verb had sent its events by then";; *) bad "[$p] the verb never reached its flag (the intercept is vacuous)";; esac
      [ ! -s "$f.code" ] && ok "[$p] and was still running after the change" || bad "[$p] the run had ended before the change was over (the intercept is vacuous)"
      wait "$vp" 2>/dev/null
      [ "$(cat "$f.code")" = 200 ] && ok "[$p] the run succeeds" || bad "[$p] the held run answered $(cat "$f.code")"
      arrives "[$p] control: its event on the unchanged topic is sent" "$f.$change.other" EP-ACROSS
      sig "[$p] one after the run" "$t" EP-LATER
      arrives "[$p] the stream across the $change is live" "$f.$change" EP-LATER
      lacks "[$p] and did not get the run's event" EP-ACROSS "$(cat "$f.$change")"
      [ "$(gaps "$(cat "$f.$change")")" = 0 ] && ok "[$p] nor a gap for it" || bad "[$p] a dropped ephemeral event caused a gap: $(tr '\n' '~' <"$f.$change" | cut -c1-300)"
    done
  fi
  for pid in $EPIDS; do kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; done
}

say "Build host"
if [ -n "$PG_ADMIN_URL" ]; then
  command -v docker >/dev/null 2>&1 || command -v psql >/dev/null 2>&1 || { echo "RESTACT_DATABASE_URL is set but neither psql nor docker is available"; exit 2; }
  cargo build -p restactd --features postgres >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
else
  cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
fi
if [ ! -f "$JS_RUNNER" ]; then
  [ "${RESTACT_REQUIRE_JS:-}" = 1 ] && { echo "RESTACT_REQUIRE_JS=1 but the JS runner is not built (scripts/build-js-runner.sh)"; exit 2; }
  echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0
fi
: >"$LOG"

if [ -n "$PG_ADMIN_URL" ]; then
  say "In-process (PostgreSQL)"
  start_host || exit 1
  matrix pginproc
  prop_cases pginproc
  own_commit_cases pginproc inproc
  live_control_case pginproc
  ephemeral_cases pginproc inproc
  say "Under process isolation (PostgreSQL)"
  start_host RESTACT_ISOLATION=process || exit 1
  matrix pgisolation
  prop_cases pgisolation
  late_cases pgisolation
  own_commit_cases pgisolation iso
  quiet_runs_case pgisolation
  live_control_case pgisolation
  ephemeral_cases pgisolation iso
  say "In-process at atomic-invocation (PostgreSQL)"
  start_host RESTACT_CONSISTENCY=atomic-invocation || exit 1
  own_commit_cases pgheld held
  say "Under process isolation at atomic-invocation (PostgreSQL)"
  start_host RESTACT_ISOLATION=process RESTACT_CONSISTENCY=atomic-invocation || exit 1
  own_commit_cases pgatomic iso
  say "Results: $PASS passed, $FAIL failed"
  [ "$FAIL" = 0 ] || exit 1
  exit 0
fi

say "In-process"
start_host || exit 1
matrix inproc
prop_cases inproc
own_commit_cases inproc inproc
live_control_case inproc
ephemeral_cases inproc inproc
tombstone_cases inproc
durable_cases inprocd ""

say "Under process isolation"
start_host RESTACT_ISOLATION=process || exit 1
matrix isolation
prop_cases isolation
tombstone_cases isolation
late_cases isolation
own_commit_cases isolation iso
quiet_runs_case isolation
live_control_case isolation
ephemeral_cases isolation iso
lost_worker_mark_case isolation
prop_events_off_cases isolation "RESTACT_ISOLATION=process"
durable_cases isolationd "RESTACT_ISOLATION=process"

say "In-process at atomic-invocation"
start_host RESTACT_CONSISTENCY=atomic-invocation || exit 1
own_commit_cases held held

say "Under process isolation at atomic-invocation"
start_host RESTACT_ISOLATION=process RESTACT_CONSISTENCY=atomic-invocation || exit 1
own_commit_cases atomic iso

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
