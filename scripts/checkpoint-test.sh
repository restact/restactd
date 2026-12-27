#!/usr/bin/env bash
# Durable store lifecycle: checkpoints (ADR-0048), clean-reset (ADR-0047), and restart persistence (ADR-0016).
#
# Starts its own hosts (RESTACT_TEST_PORT, default 8085, so a dev host on 8080 is undisturbed) over
# durable stores and asserts:
#   (1) default OFF: /admin/checkpoint and /admin/reset 404 (OPTIONS/GET/PUT too) and discovery omits both;
#   (2) persistence across restart: uploaded verb + blobs + deployments.json, page-token.key (32B, 0600) +
#       pre-restart pagination token, keyed JSON/binary ETags + If-Match, registry replace/literal-vs-wildcard
#       order on both backends, and legacy manifest (stripped imports) compile-fallback;
#   (3) auth gating (HS256) for checkpoint (role:wizard) + @host/checkpoint SSE events + snapshot/restore drill +
#       foreign/top-level format.json boot refusals + auth gating for reset (role:admin);
#   (4) clean-reset wipe matrix (seeded host, RESTACT_ADMIN_RESET=public): verb/object/listing/SSE wipe,
#       bootstrapped demo:run reseed, post-reset JS deploy, idempotent second reset, disk persistence across
#       restart, process-isolation parity, and RESTACT_MAX_WASM_INFLIGHT=0 503 quiesce refusal (both backends);
#   (5) checkpoint matrix under process isolation (ADR-0019).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

RESTACT_TEST_PORT="${RESTACT_TEST_PORT:-8085}"   # own default so a dev host on 8080 is undisturbed
. ./scripts/lib/test-host.sh   # cwd is the repo root (cd above); RESTACT_TEST_PORT knob + port-scoped cleanup (restact#300)
. ./scripts/lib/run-dir.sh
test_host_preflight
unset RESTACT_SEED_DIRS   # unseeded by default; the reset legs explicitly pass the default seed bundles
SEED_DEFAULT="$_TH_ROOT/examples:$_TH_ROOT/scripts/fixtures/docs"
B=127.0.0.1:$RESTACT_TEST_PORT
curl -sf "$B/healthz" >/dev/null 2>&1 && { echo "error: a host already answers on :$RESTACT_TEST_PORT; pick a free RESTACT_TEST_PORT" >&2; exit 2; }
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
JA='Content-Type: application/json'
JS='Content-Type: text/javascript'
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PASS=0; FAIL=0; HOST=; DATA=; OUTER_DATA=; run_dir_init checkpoint; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
# bodyeq DESC WANT curl-args... — HTTP 2xx AND the body is exactly WANT (no substring match).
bodyeq() { local d="$1" w="$2"; shift 2; local o c g; o="$(curl -gs -w $'\n%{http_code}' "$@")"; c="${o##*$'\n'}"; g="${o%$'\n'*}"
  case "$c" in 2??) [ "$g" = "$w" ] && ok "$d" || bad "$d — wanted exactly '$w', got '$g'";; *) bad "$d — wanted 2xx, got HTTP $c: '$g'";; esac; }
nbody(){ local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — must NOT contain *$w*, got '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; [ -n "$OUTER_DATA" ] && rm -rf "$OUTER_DATA"; run_dir_finish "$rc"; }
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
  env RESTACT_DATA_DIR="$DATA" RESTACT_BIND="$B" "$@" \
      ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

[ -x target/debug/restactd ] || { echo "build first: cargo build -p restactd" >&2; exit 1; }
command -v openssl >/dev/null 2>&1 || { echo "openssl required" >&2; exit 1; }
build_guest component demo || { echo "demo build failed" >&2; exit 2; }
HAVE_JS=0; [ -f "$JS_RUNNER" ] && HAVE_JS=1
if [ "$HAVE_JS" = 0 ] && [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then
  echo "RESTACT_REQUIRE_JS=1 but JS runner missing ($JS_RUNNER)" >&2; exit 2
fi

# JWT minting (HS256).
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
WIZ="$(mint root '["wizard"]')"
ADMIN="$(mint root '["admin"]')"
PLAYER="$(mint alice '["player"]')"

# --- (1) Default OFF + persistence across restart (shared first host) -----------------------------
say "(1) default OFF for /admin/checkpoint and /admin/reset + persistence across restart"
start_host || exit 1
nbody "discovery omits admin-checkpoint when unconfigured" 'admin-checkpoint' "$B/.well-known/restact"
code "POST /admin/checkpoint is 404 when unconfigured" 404 -X POST "$B/admin/checkpoint"
code "OPTIONS /admin/checkpoint is 404 when unconfigured" 404 -X OPTIONS "$B/admin/checkpoint"
code "GET /admin/checkpoint is 404 when unconfigured (route not revealed)" 404 "$B/admin/checkpoint"
code "PUT /admin/checkpoint is 404 when unconfigured (route not revealed)" 404 -X PUT "$B/admin/checkpoint"
nbody "discovery omits admin-reset when unconfigured" 'admin-reset' "$B/.well-known/restact"
code "POST /admin/reset is 404 when unconfigured" 404 -X POST "$B/admin/reset"
code "OPTIONS /admin/reset is 404 when unconfigured" 404 -X OPTIONS "$B/admin/reset"
code "GET /admin/reset is 404 when unconfigured (route not revealed)" 404 "$B/admin/reset"
code "PUT /admin/reset is 404 when unconfigured (route not revealed)" 404 -X PUT "$B/admin/reset"

# Persistence leg (ADR-0016, ADR-0071, ADR-0148): upload verb + page-token + keyed ETags, then restart.
code "uploaded persist:echo" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=persist:echo&kind=action&$WALL"
got=$(curl -gs -X POST --data-binary 'echo durable' "$B/act/persist:echo")
[ "$got" = "durable" ] && ok "invoke before restart -> '$got'" || bad "invoke before restart -> '$got'"
for o in pg/1 pg/2; do
  curl -gs -o /dev/null -X PUT -H "$JA" --data '{"k":"v"}' "$B/act/$o"
done
PAGE1=$(curl -gs "$B/act?pageSize=1")
TOK=$(printf '%s' "$PAGE1" | sed -n 's/.*"nextPageToken":"\([^"]*\)".*/\1/p')
P1=$(printf '%s' "$PAGE1" | sed -n 's/.*"path":"\([^"]*\)".*/\1/p')
[ -n "$TOK" ] && ok "first page carries a nextPageToken" || bad "first page has no nextPageToken: $PAGE1"
etag_of() { curl -gs -o /dev/null -D - "$B/act/$1" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}'; }
curl -gs -o /dev/null -X PUT -H "$JA" --data '{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/etag/json"
curl -gs -o /dev/null -X PUT -H 'Content-Type: image/png' --data-binary 'persist-bytes' "$B/act/etag/bin"
EJ0="$(etag_of etag/json)"; EB0="$(etag_of etag/bin)"
[ -n "$EJ0" ] && [ -n "$EB0" ] && ok "JSON and binary objects carry ETags" || bad "missing ETag (json='$EJ0' bin='$EB0')"
[ "$EJ0" != "\"$(printf '%s' '{"k":"v"}' | sha256sum | cut -d' ' -f1)\"" ] && ok "ADR-0148: the JSON tag is not sha256 of the readable map" || bad "ADR-0148: the JSON tag is sha256 of the readable map"
[ "$EB0" != "\"$(printf '%s' 'persist-bytes' | sha256sum | cut -d' ' -f1)\"" ] && ok "ADR-0148: the binary tag is not the content hash" || bad "ADR-0148: the binary tag is the content hash"
stop_host

KEYFILE="$DATA/store/page-token.key"
if [ -f "$KEYFILE" ]; then
  [ "$(file_size "$KEYFILE")" = 32 ] && ok "page-token.key is 32 bytes" || bad "page-token.key is $(file_size "$KEYFILE") bytes, want 32"
  [ "$(file_mode "$KEYFILE")" = 600 ] && ok "page-token.key is mode 600" || bad "page-token.key is mode $(file_mode "$KEYFILE"), want 600"
else
  bad "no $KEYFILE: the server must create its page-token key at first boot"
fi
ls "$DATA"/store/blobs/*.wasm >/dev/null 2>&1 && ok "blob written under $DATA/store/blobs" || bad "no blob on disk"
grep -q 'persist:echo' "$DATA/store/deployments.json" 2>/dev/null && ok "manifest records persist:echo" || bad "manifest missing persist:echo"

say "(2) restart over the same data dir — verb, page token, ETags, and legacy manifest fallback"
start_host_same || exit 1
got=$(curl -gs -X POST --data-binary 'echo survived' "$B/act/persist:echo")
[ "$got" = "survived" ] && ok "invoke after restart -> '$got' (restored from store)" || bad "invoke after restart -> '$got'"
curl -gs "$B/.well-known/restact" | grep -q 'persist:echo' && ok "discovery lists restored verb" || bad "discovery missing restored verb"
PAGE2=$(curl -gs -w '\n%{http_code}' "$B/act?pageSize=1&pageToken=$TOK")
c2="${PAGE2##*$'\n'}"
[ "$c2" = 200 ] && ok "a pre-restart listing token is accepted after the restart" || bad "pre-restart token refused after restart (HTTP $c2): $PAGE2"
case "$PAGE2" in *"\"path\":\"$P1\""*) bad "the resumed page repeats $P1";; *'"path"'*) ok "and returns the next page, not the first";; *) bad "resumed page has no object: $PAGE2";; esac
[ "$(etag_of etag/json)" = "$EJ0" ] && ok "the JSON object's tag survives the restart" || bad "JSON tag changed across the restart ($EJ0 -> $(etag_of etag/json))"
[ "$(etag_of etag/bin)" = "$EB0" ] && ok "the binary object's tag survives the restart" || bad "binary tag changed across the restart ($EB0 -> $(etag_of etag/bin))"
c3=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H "$JA" -H "If-Match: $EJ0" --data '{"k":"v2"}' "$B/act/etag/json")
[ "$c3" = 204 ] && ok "a pre-restart If-Match is honoured after the restart" || bad "pre-restart If-Match refused after restart (HTTP $c3)"
stop_host

# Backward-compat: a pre-PERF-C2 manifest (no "imports") recovers by compiling.
python3 - "$DATA/store/deployments.json" <<'PY'
import json, sys
p = sys.argv[1]
recs = json.load(open(p))
for r in recs:
    r.pop("imports", None)
json.dump(recs, open(p, "w"), indent=2)
PY
if grep -q '"imports"' "$DATA/store/deployments.json"; then bad "imports not stripped from manifest"; else ok "stripped imports from manifest (simulates old store)"; fi
start_host_same || exit 1
got=$(curl -gs -X POST --data-binary 'echo legacy' "$B/act/persist:echo")
[ "$got" = "legacy" ] && ok "invoke after import-strip -> '$got' (compile-fallback)" || bad "invoke after import-strip -> '$got'"
stop_host

# Registry restart parity (in-process + process isolation worker restore).
registry_restart_cell() {
  local label="$1"; shift
  OUTER_DATA="$DATA"
  say "Several deployments restart as they were ($label): replace at one key, literal vs wildcard, discovery order"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-persist-reg.XXXXXX")"
  start_host_same "$@" || { DATA="$OUTER_DATA"; OUTER_DATA=; return 1; }
  local spec c
  for spec in "reg:a&description=first" "reg:a&description=second" "reg/{id}:b&description=wild" "reg/7:b&description=lit" "reg:c&description=third"; do
    c=$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=$spec&kind=action&$WALL")
    [ "$c" = "201" ] && ok "[$label] deployed $spec (201)" || bad "[$label] deploy $spec -> HTTP $c"
  done
  reg_state() {
    local r
    curl -gs "$B/.well-known/restact" | python3 -c 'import json,sys; print(" ".join(v["route"] for v in json.load(sys.stdin)["verbs"] if v["route"].startswith("reg")))'
    for r in reg:a reg/7:b reg/8:b reg:c; do
      printf '%s=%s ' "$r" "$(curl -gs "$B/act/$r/meta" | python3 -c 'import json,sys; v=json.load(sys.stdin); print(v["route"], v["verb"].get("description"))')"
    done
    printf 'invoke=%s' "$(curl -gs -X POST --data-binary 'echo hi' "$B/act/reg/8:b")"
  }
  local WANT_REG='reg/7:b reg/{id}:b reg:a reg:c reg:a=reg:a second reg/7:b=reg/7:b lit reg/8:b=reg/{id}:b wild reg:c=reg:c third invoke=hi'
  local BEFORE_REG AFTER_REG
  BEFORE_REG="$(reg_state | tr '\n' ' ')"; BEFORE_REG="${BEFORE_REG% }"
  [ "$BEFORE_REG" = "$WANT_REG" ] && ok "[$label] before restart: later upload wins, literal beats wildcard, discovery sorted" || bad "[$label] before restart: '$BEFORE_REG'"
  stop_host
  start_host_same "$@" || { DATA="$OUTER_DATA"; OUTER_DATA=; return 1; }
  AFTER_REG="$(reg_state | tr '\n' ' ')"; AFTER_REG="${AFTER_REG% }"
  [ "$AFTER_REG" = "$BEFORE_REG" ] && ok "[$label] after restart every route resolves and lists as it did" || bad "[$label] after restart: '$AFTER_REG' (before: '$BEFORE_REG')"
  stop_host
  rm -rf "$DATA"; DATA="$OUTER_DATA"; OUTER_DATA=
}
registry_restart_cell "in-process"
registry_restart_cell "process-isolation" RESTACT_ISOLATION=process

# --- (3) Checkpoint auth gating, lifecycle SSE, restore drill, format stamp, & reset auth gating ---
ckpt_matrix() {
  local label="$1"
  body "[$label] discovery advertises admin-checkpoint" 'admin-checkpoint' "$B/.well-known/restact"
  code "[$label] anonymous checkpoint is 401 (M3)" 401 -X POST "$B/admin/checkpoint"
  code "[$label] a non-matching principal is 403" 403 -X POST -H "Authorization: Bearer $PLAYER" "$B/admin/checkpoint"
  code "[$label] OPTIONS answers when configured" 204 -X OPTIONS "$B/admin/checkpoint"

  code "[$label] probe write lands" 201 -X PUT -H "$JA" -H "Authorization: Bearer $WIZ" \
    --data-binary '{"v":"before"}' "$B/act/ck/probe"

  local sse="$RUN_DIR/ckpt-sse.$label.txt"
  curl -gsN -m 8 -H 'Accept: text/event-stream' -H "Authorization: Bearer $WIZ" \
    "$B/act/@host/checkpoint" >"$sse" 2>/dev/null &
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

  for _ in $(seq 1 80); do grep -q '^data: .*"ok":' "$sse" && break; sleep 0.1; done
  kill "$SSE_PID" 2>/dev/null; wait "$SSE_PID" 2>/dev/null
  grep -q 'checkpoint-started'  "$sse" && ok "[$label] SSE saw checkpoint-started"  || bad "[$label] no checkpoint-started in SSE ($(cat "$sse"))"
  grep -q 'checkpoint-finished' "$sse" && ok "[$label] SSE saw checkpoint-finished" || bad "[$label] no checkpoint-finished in SSE"
  grep -q '"ok":true' "$sse" && ok "[$label] finished event reports ok:true" || bad "[$label] finished event not ok"
}

say "(3) auth gating + lifecycle events (checkpoint + reset on one HS256 host, in-process)"
start_host RESTACT_ADMIN_CHECKPOINT=role:wizard RESTACT_ADMIN_RESET=role:admin RESTACT_JWT_SECRET="$SECRET" || exit 1
ckpt_matrix "in-process"

# Reset auth gating on the same HS256 host (before the restore drill mutates/restores the store).
body "configured+auth host advertises admin-reset" 'admin-reset' "$B/.well-known/restact"
code "anonymous reset is 401 (M3)" 401 -X POST "$B/admin/reset"
code "a non-matching principal is 403" 403 -X POST -H "Authorization: Bearer $PLAYER" "$B/admin/reset"

say "(4) the restore story: snapshot -> mutate -> restore -> pre-mutation value"
code "mutate AFTER the snapshot" 204 -X PUT -H "$JA" -H "Authorization: Bearer $WIZ" \
  --data-binary '{"v":"after"}' "$B/act/ck/probe"
body "the live value is the mutation" '"after"' -H "Authorization: Bearer $WIZ" "$B/act/ck/probe"
stop_host
rm -rf "$DATA/store"
cp -R "$DATA/snapshots/$SNAP/." "$DATA/"
rm -f "$DATA/CHECKPOINT.json"
start_host_same RESTACT_ADMIN_CHECKPOINT=role:wizard RESTACT_ADMIN_RESET=role:admin RESTACT_JWT_SECRET="$SECRET" || exit 1
body "the pre-mutation value is restored" '"before"' -H "Authorization: Bearer $WIZ" "$B/act/ck/probe"
body "role:admin resets (200)" '"reset":true' -X POST -H "Authorization: Bearer $ADMIN" "$B/admin/reset"

say "(5) the format stamp guards the store root"
[ -f "$DATA/store/format.json" ] && ok "restored store/ carries format.json" || bad "store/format.json missing after restore"
stop_host
printf '%s' '{"format":"something-else/9"}' > "$DATA/store/format.json"
env RESTACT_DATA_DIR="$DATA" RESTACT_BIND="$B" ./target/debug/restactd >"$LOG" 2>&1 &
FOREIGN=$!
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
env RESTACT_DATA_DIR="$DATA" RESTACT_BIND="$B" ./target/debug/restactd >"$LOG" 2>&1 &
TOPL=$!
if ! test_host_wait_exit "$TOPL" 60 curl -sf -m 2 "$B/healthz"; then
  bad "a top-level format.json must be a fatal boot refusal: $(test_host_not_refused "$LOG")"
elif [ "$TEST_HOST_EXIT" = 0 ]; then
  bad "a top-level format.json must be a fatal boot refusal, but the host exited 0"
else
  if grep -qi 'layout' "$LOG" && grep -qi 'migrat' "$LOG"; then ok "top-level format.json refused at startup, naming the layout and that nothing migrates it"
  else bad "host exited but not with the layout refusal ($(cat "$LOG"))"; fi
fi

say "(6) checkpoint matrix under process isolation (ADR-0019)"
start_host RESTACT_ADMIN_CHECKPOINT=role:wizard RESTACT_JWT_SECRET="$SECRET" RESTACT_ISOLATION=process || exit 1
ckpt_matrix "process"

# --- (7) Clean-reset wipe matrix & quiesce refusal (ADR-0047) -------------------------------------
COUNTER='function invoke(i){ var n = parseInt(obj.get("n")||"0",10)+1; obj.set("n", String(n)); return String(n); }'

wipe_matrix() {
  local label="$1"
  body "[$label] discovery advertises admin-reset" 'admin-reset' "$B/.well-known/restact"
  code "[$label] deploy a JS counter" 201 -X POST -H "$JS" --data-binary "$COUNTER" \
    "$B/act/modules?verb=ctr/1:bump&kind=action&lang=text/javascript&$WALL"
  bodyeq "[$label] counter increments" '1' -X POST "$B/act/ctr/1:bump"
  body "[$label] object data exists" '"n"' "$B/act/ctr/1"
  body "[$label] object listed" 'ctr/1' "$B/act"
  body "[$label] SSE replay ring holds the event" 'onCreate' \
    -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' -m 2 "$B/act/ctr/1"
  body "[$label] reset returns {\"reset\":true}" '"reset":true' -X POST "$B/admin/reset"
  code "[$label] the deployed verb is gone" 404 -X POST "$B/act/ctr/1:bump"
  code "[$label] the object data is gone" 404 "$B/act/ctr/1"
  nbody "[$label] the object listing is clean" 'ctr/1' "$B/act"
  nbody "[$label] the SSE replay ring is empty" 'onCreate' \
    -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' -m 2 "$B/act/ctr/1"
  body "[$label] bootstrapped demo:run survives (reseeded)" '4' \
    -X POST --data-binary 'count w x y z' "$B/act/demo:run"
  code "[$label] a JS verb deploys after the reset" 201 -X POST -H "$JS" --data-binary "$COUNTER" \
    "$B/act/modules?verb=ctr/1:bump&kind=action&lang=text/javascript&$WALL"
  bodyeq "[$label] the post-reset JS verb runs" '1' -X POST "$B/act/ctr/1:bump"
  body "[$label] a second reset is idempotent" '"reset":true' -X POST "$B/admin/reset"
}

refusal_cell() {
  local label="$1"
  code "[$label] cap 0: a JS verb deploys" 201 -X POST -H "$JS" --data-binary "$COUNTER" \
    "$B/act/modules?verb=ctr/1:bump&kind=action&lang=text/javascript&$WALL"
  bodyeq "[$label] cap 0: the counter increments" '1' -X POST "$B/act/ctr/1:bump"
  code "[$label] cap 0: the reset refuses 503" 503 -X POST "$B/admin/reset"
  body "[$label] cap 0: the refusal says it changed nothing" 'changed nothing' -X POST "$B/admin/reset"
  bodyeq "[$label] cap 0: the verb and its object survive" '2' -X POST "$B/act/ctr/1:bump"
}

if [ "$HAVE_JS" = 1 ]; then
  say "(7) clean-reset wipe matrix (seeded, in-process + restart persistence)"
  start_host RESTACT_ADMIN_RESET=public RESTACT_SEED_DIRS="$SEED_DEFAULT" || exit 1
  wipe_matrix "in-process"
  code "post-reset write lands" 201 -X PUT -H "$JA" --data-binary '{"alive":"yes"}' "$B/act/fresh/1"
  start_host_same RESTACT_ADMIN_RESET=public RESTACT_SEED_DIRS="$SEED_DEFAULT" || exit 1
  code "the pre-reset object stays gone across restart" 404 "$B/act/ctr/1"
  body "the post-reset object survived the restart" '"alive"' "$B/act/fresh/1"

  say "(8) clean-reset wipe matrix under process isolation (seeded)"
  start_host RESTACT_ADMIN_RESET=public RESTACT_SEED_DIRS="$SEED_DEFAULT" RESTACT_ISOLATION=process || exit 1
  wipe_matrix "process"

  say "(9) wasm in-flight cap 0: reset refuses 503 and changes nothing, both backends"
  start_host RESTACT_ADMIN_RESET=public RESTACT_MAX_WASM_INFLIGHT=0 || exit 1
  refusal_cell "in-process"
  start_host RESTACT_ADMIN_RESET=public RESTACT_MAX_WASM_INFLIGHT=0 RESTACT_ISOLATION=process || exit 1
  refusal_cell "process"
else
  echo "  (skip) clean-reset JS legs: JS runner missing ($JS_RUNNER)"
fi

say "summary"
printf '  %d passed, %d failed\n' "$PASS" "$FAIL"
exit $(( FAIL > 0 ))
