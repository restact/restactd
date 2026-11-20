#!/usr/bin/env bash
# Durable checkpoints (ADR-0048): `POST /admin/checkpoint` snapshots the durable
# store; `@host/checkpoint` carries the started/finished lifecycle events.
#
# Starts its own host (RESTACT_TEST_PORT, default 8085, so a dev host on 8080 is undisturbed) over a
# durable store and asserts:
#   (1) OFF by default: the route 404s (OPTIONS too) and discovery omits the token;
#   (2) auth gating with HS256 + role:wizard: anonymous -> 401 (M3), wrong
#       role -> 403, wizard -> 200 with a snapshot name;
#   (3) the SSE stream on @host/checkpoint sees checkpoint-started/-finished;
#   (4) THE RESTORE STORY: checkpoint -> mutate -> stop host -> copy the snapshot
#       over a wiped data dir -> restart -> the pre-mutation value is back;
#   (5) the format stamp: the restored root still carries format.json, and a
#       foreign-format root is refused at startup;
#   (6) the matrix again under process isolation (ADR-0019) for backend parity.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export RESTACT_DOCS_DIR="${RESTACT_DOCS_DIR:-$ROOT/scripts/fixtures/docs}"   # fixture docs, never live docs/ (restact#372)
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

RESTACT_TEST_PORT="${RESTACT_TEST_PORT:-8085}"   # own default so a dev host on 8080 is undisturbed
. ./scripts/lib/test-host.sh   # cwd is the repo root (cd above); RESTACT_TEST_PORT knob + port-scoped cleanup (restact#300)
. ./scripts/lib/run-dir.sh
unset RESTACT_EXAMPLES   # test-host.sh turns example content on; this suite's hosts boot without it, as before
B=localhost:$RESTACT_TEST_PORT
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init checkpoint; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody(){ local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — must NOT contain *$w*, got '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

# start_host [extra KEY=VAL env...] — fresh data dir.
start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-ckpt.XXXXXX")"
  start_host_same "$@"
}
# start_host_same [env...] — restart over the CURRENT data dir (persistence).
start_host_same() {
  stop_host
  env RESTACT_DATA_DIR="$DATA" RESTACT_BIND=127.0.0.1:$RESTACT_TEST_PORT "$@" \
      ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

[ -x target/debug/restactd ] || { echo "build first: cargo build -p restactd" >&2; exit 1; }

# JWT minting (HS256), as in reset-test.sh.
SECRET="test-secret-padding-to-32-bytes-or-more"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() {  # mint <sub> <roles-json-or-empty>
  local sub="$1" roles="${2:-}" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  if [ -n "$roles" ]; then
    p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp,\"roles\":$roles}" | b64url)
  else
    p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  fi
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}
command -v openssl >/dev/null 2>&1 || { echo "openssl required" >&2; exit 1; }
WIZ="$(mint root '["wizard"]')"; PLAYER="$(mint alice '["player"]')"

# The checkpoint matrix, parameterized by backend label. Assumes a host started
# with RESTACT_ADMIN_CHECKPOINT=role:wizard + RESTACT_JWT_SECRET.
ckpt_matrix() {
  local label="$1"
  body "[$label] discovery advertises admin-checkpoint" 'admin-checkpoint' "$B/.well-known/restact"
  code "[$label] anonymous checkpoint is 401 (M3)" 401 -X POST "$B/admin/checkpoint"
  code "[$label] a non-matching principal is 403" 403 -X POST -H "Authorization: Bearer $PLAYER" "$B/admin/checkpoint"
  code "[$label] OPTIONS answers when configured" 204 -X OPTIONS "$B/admin/checkpoint"

  # Durable value BEFORE the snapshot.
  code "[$label] probe write lands" 201 -X PUT -H "$JA" -H "Authorization: Bearer $WIZ" \
    --data-binary '{"v":"before"}' "$B/v1/ck/probe"

  # SSE listener on the host topic (background), then checkpoint.
  local sse="$RUN_DIR/ckpt-sse.$label.txt"
  curl -gsN -m 8 -H 'Accept: text/event-stream' -H "Authorization: Bearer $WIZ" \
    "$B/v1/@host/checkpoint" >"$sse" 2>/dev/null &
  local SSE_PID=$!
  sleep 0.5
  local resp; resp="$(curl -gs -X POST -H "Authorization: Bearer $WIZ" "$B/admin/checkpoint")"
  case "$resp" in
    *'"checkpoint":true'*) ok "[$label] wizard checkpoint returns checkpoint:true";;
    *) bad "[$label] checkpoint response: $resp";;
  esac
  SNAP="$(printf '%s' "$resp" | sed -n 's/.*"snapshot":"\([^"]*\)".*/\1/p')"
  [ -n "$SNAP" ] && ok "[$label] snapshot named ($SNAP)" || bad "[$label] no snapshot name in $resp"
  [ -d "$DATA/snapshots/$SNAP" ] && ok "[$label] snapshot dir exists under snapshots/" || bad "[$label] missing $DATA/snapshots/$SNAP"
  [ -f "$DATA/snapshots/$SNAP/CHECKPOINT.json" ] && ok "[$label] CHECKPOINT.json stamped" || bad "[$label] CHECKPOINT.json missing"
  [ -f "$DATA/snapshots/$SNAP/store/format.json" ] && ok "[$label] store format stamp copied" || bad "[$label] store/format.json missing in snapshot"
  [ -d "$DATA/snapshots/$SNAP/store/state" ] && ok "[$label] store/state/ copied" || bad "[$label] store/state/ missing in snapshot"
  [ ! -e "$DATA/snapshots/$SNAP/format.json" ] && ok "[$label] the snapshot top level carries no format.json (it is under store/)" || bad "[$label] a format.json sits at the snapshot top level"

  # The events arrived on the stream. The finished event is published before the POST answers, but a loaded
  # box can delay its frame, so poll for its data line (8 s at most).
  for _ in $(seq 1 80); do grep -q '^data: .*"ok":' "$sse" && break; sleep 0.1; done
  kill "$SSE_PID" 2>/dev/null; wait "$SSE_PID" 2>/dev/null
  grep -q 'checkpoint-started'  "$sse" && ok "[$label] SSE saw checkpoint-started"  || bad "[$label] no checkpoint-started in SSE ($(cat "$sse"))"
  grep -q 'checkpoint-finished' "$sse" && ok "[$label] SSE saw checkpoint-finished" || bad "[$label] no checkpoint-finished in SSE"
  grep -q '"ok":true' "$sse" && ok "[$label] finished event reports ok:true" || bad "[$label] finished event not ok"
}

say "(1) default OFF: 404 + undiscovered"
start_host || exit 1
nbody "discovery omits admin-checkpoint when unconfigured" 'admin-checkpoint' "$B/.well-known/restact"
code "POST /admin/checkpoint is 404 when unconfigured" 404 -X POST "$B/admin/checkpoint"
code "OPTIONS /admin/checkpoint is 404 when unconfigured" 404 -X OPTIONS "$B/admin/checkpoint"
code "GET /admin/checkpoint is 404 when unconfigured (route not revealed)" 404 "$B/admin/checkpoint"
code "PUT /admin/checkpoint is 404 when unconfigured (route not revealed)" 404 -X PUT "$B/admin/checkpoint"

say "(2)+(3) auth gating + lifecycle events (in-process backend)"
start_host RESTACT_ADMIN_CHECKPOINT=role:wizard RESTACT_JWT_SECRET="$SECRET" || exit 1
ckpt_matrix "in-process"

say "(4) the restore story: snapshot -> mutate -> restore -> pre-mutation value"
code "mutate AFTER the snapshot" 204 -X PUT -H "$JA" -H "Authorization: Bearer $WIZ" \
  --data-binary '{"v":"after"}' "$B/v1/ck/probe"
body "the live value is the mutation" '"after"' -H "Authorization: Bearer $WIZ" "$B/v1/ck/probe"
stop_host
# Restore: wipe the live store, copy the snapshot (store/ + the root-level files) over the data dir.
rm -rf "$DATA/store"
cp -R "$DATA/snapshots/$SNAP/." "$DATA/"
rm -f "$DATA/CHECKPOINT.json"
start_host_same RESTACT_ADMIN_CHECKPOINT=role:wizard RESTACT_JWT_SECRET="$SECRET" || exit 1
body "the pre-mutation value is restored" '"before"' -H "Authorization: Bearer $WIZ" "$B/v1/ck/probe"

say "(5) the format stamp guards the store root"
[ -f "$DATA/store/format.json" ] && ok "restored store/ carries format.json" || bad "store/format.json missing after restore"
stop_host
printf '%s' '{"format":"something-else/9"}' > "$DATA/store/format.json"
env RESTACT_DATA_DIR="$DATA" RESTACT_BIND=127.0.0.1:$RESTACT_TEST_PORT ./target/debug/restactd >"$LOG" 2>&1 &
FOREIGN=$!
# ADR-0100's F-2 amendment (2026-09-24): open_backends no longer falls back to an
# ephemeral MemStore on ANY FsStore::open failure (including this foreign
# format.json stamp) — it is now a fatal boot refusal (std::process::exit(1)),
# matching a bad RESTACT_DATABASE_URL. The old "still alive, warned" branch is
# unreachable now; require the exit plus the fatal line naming RESTACT_DATA_DIR.
if ! test_host_wait_exit "$FOREIGN" 60 curl -sf -m 2 "$B/healthz"; then
  bad "foreign-format store must be a fatal boot refusal: $(test_host_not_refused "$LOG")"
elif [ "$TEST_HOST_EXIT" = 0 ]; then
  bad "foreign-format store must be a fatal boot refusal, but the host exited 0"
else
  if grep -q "fatal: cannot open RESTACT_DATA_DIR=$DATA:" "$LOG" && grep -q 'refusing to load' "$LOG"; then
    ok "foreign format refused at startup (fatal boot refusal)"
  else
    bad "host exited but not with the expected fatal refusal line ($(cat "$LOG"))"
  fi
fi
HOST=

say "(5b) a format.json at the data dir top level (not under store/) is refused, never migrated (#1512)"
cp "$DATA/snapshots/$SNAP/store/format.json" "$DATA/store/format.json"
printf '%s' '{"format":"restact-fsstore/1","createdAt":1}' > "$DATA/format.json"
env RESTACT_DATA_DIR="$DATA" RESTACT_BIND="127.0.0.1:$RESTACT_TEST_PORT" ./target/debug/restactd >"$LOG" 2>&1 &
TOPL=$!
if ! test_host_wait_exit "$TOPL" 60 curl -sf -m 2 "$B/healthz"; then
  bad "a top-level format.json must be a fatal boot refusal: $(test_host_not_refused "$LOG")"
elif [ "$TEST_HOST_EXIT" = 0 ]; then
  bad "a top-level format.json must be a fatal boot refusal, but the host exited 0"
else
  if grep -qi 'layout' "$LOG" && grep -qi 'migrat' "$LOG"; then ok "top-level format.json refused at startup, naming the layout and that nothing migrates it"
  else bad "host exited but not with the layout refusal ($(cat "$LOG"))"; fi
fi

say "(6) the matrix under process isolation (ADR-0019)"
start_host RESTACT_ADMIN_CHECKPOINT=role:wizard RESTACT_JWT_SECRET="$SECRET" RESTACT_ISOLATION=process || exit 1
ckpt_matrix "process"

say "summary"
printf '  %d passed, %d failed\n' "$PASS" "$FAIL"
exit $(( FAIL > 0 ))
