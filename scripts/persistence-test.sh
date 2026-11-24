#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Phase 4 Milestone C — durable-store persistence test (ADR-0016).
#
# Verifies an uploaded verb and its content-addressed module survive a host
# RESTART when RESTACT_DATA_DIR points at a filesystem store: upload to a first
# host, stop it, start a second host over the same data dir, and confirm the
# verb is invocable WITHOUT being re-uploaded.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-persist.XXXXXX")"
run_dir_init persistence
LOG="$RUN_DIR/host.log"
PASS=0
FAIL=0
HOST=
OUTER_DATA=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { local rc=$?; [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; rm -rf "$DATA" ${OUTER_DATA:+"$OUTER_DATA"}; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() {
  RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0; sleep 0.1; done
  return 1
}
stop_host() { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=; }

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)

say "Building host + demo"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest component demo || { echo "demo build failed"; exit 2; }

say "First host — upload persist:echo (data dir = $DATA)"
start_host || { echo "host did not start; see $LOG"; exit 2; }
code=$(curl -gs -o /dev/null -w '%{http_code}' -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=persist:echo&$WALL")
[ "$code" = "201" ] && ok "uploaded persist:echo (201)" || bad "upload failed (HTTP $code)"
got=$(curl -gs -X POST --data-binary 'echo durable' "$B/v1/persist:echo")
[ "$got" = "durable" ] && ok "invoke before restart -> '$got'" || bad "invoke before restart -> '$got'"
# restact#291: the page-token key lives in the data dir, so a listing token issued now
# is still good after the restart below.
for o in pg/1 pg/2; do
  curl -gs -o /dev/null -X PUT -H 'Content-Type: application/json' --data '{"k":"v"}' "$B/v1/$o"
done
PAGE1=$(curl -gs "$B/v1?pageSize=1")
TOK=$(printf '%s' "$PAGE1" | sed -n 's/.*"nextPageToken":"\([^"]*\)".*/\1/p')
P1=$(printf '%s' "$PAGE1" | sed -n 's/.*"path":"\([^"]*\)".*/\1/p')
[ -n "$TOK" ] && ok "first page carries a nextPageToken" || bad "first page has no nextPageToken: $PAGE1"
# ADR-0148 cell 18 (restact#252): object ETags are keyed by the persisted host key, so a JSON and a
# binary object keep their tags across the restart below, and those tags are not plain hashes.
etag_of() { curl -gs -o /dev/null -D - "$B/v1/$1" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}'; }
curl -gs -o /dev/null -X PUT -H 'Content-Type: application/json' --data '{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/v1/etag/json"
curl -gs -o /dev/null -X PUT -H 'Content-Type: image/png' --data-binary 'persist-bytes' "$B/v1/etag/bin"
EJ0="$(etag_of etag/json)"; EB0="$(etag_of etag/bin)"
[ -n "$EJ0" ] && [ -n "$EB0" ] && ok "JSON and binary objects carry ETags" || bad "missing ETag (json='$EJ0' bin='$EB0')"
[ "$EJ0" != "\"$(printf '%s' '{"k":"v"}' | sha256sum | cut -d' ' -f1)\"" ] && ok "ADR-0148: the JSON tag is not sha256 of the readable map" || bad "ADR-0148: the JSON tag is sha256 of the readable map"
[ "$EB0" != "\"$(printf '%s' 'persist-bytes' | sha256sum | cut -d' ' -f1)\"" ] && ok "ADR-0148: the binary tag is not the content hash" || bad "ADR-0148: the binary tag is the content hash"
stop_host

say "Page-token key file (ADR-0071 A4)"
KEYFILE="$DATA/store/page-token.key"
if [ -f "$KEYFILE" ]; then
  [ "$(file_size "$KEYFILE")" = 32 ] && ok "page-token.key is 32 bytes" || bad "page-token.key is $(file_size "$KEYFILE") bytes, want 32"
  [ "$(file_mode "$KEYFILE")" = 600 ] && ok "page-token.key is mode 600" || bad "page-token.key is mode $(file_mode "$KEYFILE"), want 600"
else
  bad "no $KEYFILE: the server must create its page-token key at first boot"
fi

say "On-disk content-addressed store"
ls "$DATA"/store/blobs/*.wasm >/dev/null 2>&1 && ok "blob written under $DATA/store/blobs" || bad "no blob on disk"
grep -q 'persist:echo' "$DATA/store/deployments.json" 2>/dev/null && ok "manifest records persist:echo" || bad "manifest missing persist:echo"

say "Second host (restart, same data dir) — verb restored WITHOUT re-upload"
start_host || { echo "host did not restart; see $LOG"; exit 2; }
got=$(curl -gs -X POST --data-binary 'echo survived' "$B/v1/persist:echo")
[ "$got" = "survived" ] && ok "invoke after restart -> '$got' (restored from store)" || bad "invoke after restart -> '$got'"
curl -gs "$B/.well-known/restact" | grep -q 'persist:echo' && ok "discovery lists restored verb" || bad "discovery missing restored verb"
# The pre-restart listing token still resumes the listing (same key, same data dir).
PAGE2=$(curl -gs -w '\n%{http_code}' "$B/v1?pageSize=1&pageToken=$TOK")
c2="${PAGE2##*$'\n'}"
[ "$c2" = 200 ] && ok "a pre-restart listing token is accepted after the restart" || bad "pre-restart token refused after restart (HTTP $c2): $PAGE2"
case "$PAGE2" in *"\"path\":\"$P1\""*) bad "the resumed page repeats $P1";; *'"path"'*) ok "and returns the next page, not the first";; *) bad "resumed page has no object: $PAGE2";; esac
[ "$(etag_of etag/json)" = "$EJ0" ] && ok "the JSON object's tag survives the restart" || bad "JSON tag changed across the restart ($EJ0 -> $(etag_of etag/json))"
[ "$(etag_of etag/bin)" = "$EB0" ] && ok "the binary object's tag survives the restart" || bad "binary tag changed across the restart ($EB0 -> $(etag_of etag/bin))"
c3=$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'Content-Type: application/json' -H "If-Match: $EJ0" --data '{"k":"v2"}' "$B/v1/etag/json")
[ "$c3" = 204 ] && ok "a pre-restart If-Match is honoured after the restart" || bad "pre-restart If-Match refused after restart (HTTP $c3)"
stop_host

# The restart must also hold when the registry is restored by an isolation worker, so the cell runs in
# both roles; the second pass uses its own data dir so it restores only what it deployed.
registry_restart_cell() {
  local label="$1"
  OUTER_DATA="$DATA"
  say "Several deployments restart as they were ($label): replace at one key, a wildcard beside a literal, discovery order"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-persist-reg.XXXXXX")"
  # One registry key is deployed twice (the later upload wins), a wildcard route sits beside a literal one,
  # and discovery lists routes sorted. The restart must resolve and list them exactly as before it.
  start_host || { echo "host did not restart; see $LOG"; exit 2; }
  for spec in "reg:a&description=first" "reg:a&description=second" "reg/{id}:b&description=wild" "reg/7:b&description=lit" "reg:c&description=third"; do
    code=$(curl -gs -o /dev/null -w '%{http_code}' -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=$spec&$WALL")
    [ "$code" = "201" ] && ok "deployed $spec (201)" || bad "deploy $spec -> HTTP $code"
  done
  reg_state() {
    local r
    curl -gs "$B/.well-known/restact" | python3 -c 'import json,sys; print(" ".join(v["route"] for v in json.load(sys.stdin)["verbs"] if v["route"].startswith("reg")))'
    for r in reg:a reg/7:b reg/8:b reg:c; do
      printf '%s=%s ' "$r" "$(curl -gs "$B/v1/$r/meta" | python3 -c 'import json,sys; v=json.load(sys.stdin); print(v["route"], v["verb"].get("description"))')"
    done
    printf 'invoke=%s' "$(curl -gs -X POST --data-binary 'echo hi' "$B/v1/reg/8:b")"
  }
  WANT_REG='reg/7:b reg/{id}:b reg:a reg:c reg:a=reg:a second reg/7:b=reg/7:b lit reg/8:b=reg/{id}:b wild reg:c=reg:c third invoke=hi'
  BEFORE_REG="$(reg_state | tr '\n' ' ')"; BEFORE_REG="${BEFORE_REG% }"
  [ "$BEFORE_REG" = "$WANT_REG" ] && ok "before the restart: later upload wins, literal beats wildcard, discovery sorted" || bad "before the restart: '$BEFORE_REG'"
  stop_host
  start_host || { echo "host did not restart; see $LOG"; exit 2; }
  AFTER_REG="$(reg_state | tr '\n' ' ')"; AFTER_REG="${AFTER_REG% }"
  [ "$AFTER_REG" = "$BEFORE_REG" ] && ok "after the restart every route resolves and lists as it did" || bad "after the restart: '$AFTER_REG' (before: '$BEFORE_REG')"
  stop_host
  rm -rf "$DATA"; DATA="$OUTER_DATA"; OUTER_DATA=
}
registry_restart_cell "in process"
RESTACT_ISOLATION=process registry_restart_cell "process isolation"

say "Backward-compat: a pre-PERF-C2 manifest (no \"imports\") recovers by compiling"
# Lazy loading reads imports from the record; strip them to simulate an older
# manifest and confirm the host falls back to compiling to recover imports —
# the verb must still load, invoke, and advertise its capabilities.
python3 - "$DATA/store/deployments.json" <<'PY'
import json, sys
p = sys.argv[1]
recs = json.load(open(p))
for r in recs:
    r.pop("imports", None)
json.dump(recs, open(p, "w"), indent=2)
PY
if grep -q '"imports"' "$DATA/store/deployments.json"; then bad "imports not stripped from manifest"; else ok "stripped imports from manifest (simulates old store)"; fi
start_host || { echo "host did not restart; see $LOG"; exit 2; }
got=$(curl -gs -X POST --data-binary 'echo legacy' "$B/v1/persist:echo")
[ "$got" = "legacy" ] && ok "invoke after import-strip -> '$got' (compile-fallback)" || bad "invoke after import-strip -> '$got'"
stop_host

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
