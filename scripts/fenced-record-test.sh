#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# A deployment record whose code blob is gone or unreadable keeps applying its declared data properties and
# answers 503 `unavailable` with no `Retry-After` (its code is missing or damaged, which a retry cannot clear); it
# is never dropped from the registry. Starts its own host (HS256 auth, filesystem store) and runs every cell
# in-process and under process isolation (each worker restores the registry from the store on every request):
#   (1) control: with every blob readable, another principal's get-at / bound get / obj.query / shape-at do not
#       return an owner-only property, a listing filter on it matches nothing for them, and their write is refused;
#   (2) blob file removed: the same readers still hide it (worker restore under isolation; a restarted server
#       in-process), the anonymous data-plane GET hides it, the declaring verb answers 503 with no Retry-After,
#       and a verb whose blob reads fine still runs;
#   (3) blob bytes overwritten: the same, and the 503 carries no `Retry-After` either;
#   (4) blob restored and the host restarted: the verb runs again and the declarations still apply.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v shasum >/dev/null 2>&1 || export PATH="$PATH:/usr/bin/core_perl"

B=127.0.0.1:$RESTACT_TEST_PORT
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init fenced-record; LOG="$RUN_DIR/host.log"
OP=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
WC=examples/word-count/target/wasm32-wasip1/release/word_count.wasm
SECRET_VAL=S3CRET-1769
JA='Content-Type: application/json'

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

command -v openssl >/dev/null 2>&1 || { echo "skip: needs openssl to mint JWTs"; exit 0; }
SECRET="fenced-record-test-secret-$$-padding-to-32-bytes"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ));
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }
A=(-H "Authorization: Bearer $(mint alice)"); BOB=(-H "Authorization: Bearer $(mint bob)")

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
for f in "$OP" "$WC"; do [ -f "$f" ] || { echo "skip: $f not built (scripts/build-examples.sh)"; exit 0; }; done

start_host() { # start_host <iso> : keeps $DATA
  stop_host
  curl -sf "$B/healthz" >/dev/null 2>&1 && { bad "something already answers on $B; refusing to reuse it"; return 1; }
  local envs=(RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" RESTACT_IDENTITY_DISCLOSE_REAL=1)
  [ "$1" = process ] && envs+=(RESTACT_ISOLATION=process)
  env "${envs[@]}" ./target/debug/restactd >>"$LOG" 2>&1 &
  HOST=$!
  [ "$1" = process ] && test_host_adopt "$HOST"
  for _ in $(seq 1 600); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# body <args...> : the response body. st <args...> : the status. ra <args...> : the Retry-After header or "-".
body() { curl -gs "$@"; }
st()   { curl -gs -o /dev/null -w '%{http_code}' "$@"; }
ra()   { local h; h="$(curl -gs -o /dev/null -D - "$@" | tr -d '\r' | awk -F': ' 'tolower($1)=="retry-after"{print $2}')"; printf '%s' "${h:--}"; }

eq()   { local d="$1" w="$2" g="$3"; [ "$g" = "$w" ] && ok "$d" || bad "$d: wanted '$w', got '$g'"; }
lacks(){ local d="$1" n="$2" g="$3"; case "$g" in *"$n"*) bad "$d: '$n' present in '$g'";; *) ok "$d";; esac; }
has()  { local d="$1" n="$2" g="$3"; case "$g" in *"$n"*) ok "$d";; *) bad "$d: wanted *$n*, got '$g'";; esac; }

probe() { body "${BOB[@]}" -X POST --data "$1" "$B/v1/bp/1:probe"; }

# readers <label> : every reader of the declaration as bob / anonymous, none may show the value.
readers() {
  local l="$1"
  eq    "$l: bob get-at of the owner-only property" "<none>" "$(probe 'getat vault/1 secret')"
  eq    "$l: bob's bound get" "<none>" "$(body "${BOB[@]}" -X POST --data 'get secret' "$B/v1/vault/1:peek")"
  lacks "$l: obj.query does not project it" "$SECRET_VAL" "$(probe 'qry vault/ secret 0 10')"
  lacks "$l: shape-at does not name it" "secret" "$(probe 'shapeat vault/1')"
  lacks "$l: anonymous GET of the object" "$SECRET_VAL" "$(body "$B/v1/vault/1")"
  lacks "$l: bob's GET of the object" "$SECRET_VAL" "$(body "${BOB[@]}" "$B/v1/vault/1")"
  lacks "$l: a listing filter on it matches nothing for bob" "vault/1" "$(body "${BOB[@]}" "$B/v1?prefix=vault/&filter=secret%3D$SECRET_VAL")"
  has   "$l: the owner still reads it" "$SECRET_VAL" "$(body "${A[@]}" "$B/v1/vault/1")"
  eq    "$l: a verb whose blob reads fine still runs" "open" "$(probe 'getat vault/1 note')"
}

# reset_secret : the owner restores the value, so a write a buggy host accepted does not confound the next phase.
reset_secret() { st "${A[@]}" -X PUT -H "$JA" -d "{\"secret\":\"$SECRET_VAL\"}" "$B/v1/vault/1" >/dev/null; }

# writes <label> : bob's verb and data-plane writes of the owner-only property are refused.
writes() {
  local l="$1" code
  lacks "$l: bob's verb write of it is refused" "ok" "$(probe 'setat vault/1 secret hacked')"
  code="$(st "${BOB[@]}" -X PUT -H "$JA" -d '{"secret":"hacked"}' "$B/v1/vault/1")"
  case "$code" in 2??) bad "$l: bob's data-plane write of it was accepted ($code)";; *) ok "$l: bob's data-plane write of it is refused ($code)";; esac
}

# fenced <label> <retry-after expected> : the declaring verb answers 503 `unavailable`.
fenced() {
  eq    "$1: the declaring verb answers 503, not 404" 503 "$(st "${BOB[@]}" -X POST "$B/v1/vault/1:open")"
  has   "$1: the code is unavailable" "unavailable" "$(body "${BOB[@]}" -X POST "$B/v1/vault/1:open")"
  eq    "$1: Retry-After" "$2" "$(ra "${BOB[@]}" -X POST "$B/v1/vault/1:open")"
}

for ISO in ${FENCED_RECORD_ISOLATIONS:-off process}; do
  say "isolation=$ISO: seed"
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-fenced-record.XXXXXX")"
  start_host "$ISO" || exit 1
  [ "$(st "${A[@]}" -X PUT -H "$JA" -d "{\"secret\":\"$SECRET_VAL\",\"note\":\"open\",\"\$policy\":{\"read\":[\"public\"],\"write\":[\"public\"],\"delete\":[\"owner\"]}}" "$B/v1/vault/1")" = 201 ] && ok "alice creates vault/1" || bad "alice creates vault/1"
  eq "alice deploys the declaring verb" 201 "$(st -g "${A[@]}" -X POST --data-binary @"$WC" "$B/v1/modules?verb=vault/{id}:open&kind=action&exec=public&wall_ms=30000")"
  eq "bob deploys the probe" 201 "$(st -g "${BOB[@]}" -X POST --data-binary @"$OP" "$B/v1/modules?verb=bp/{id}:probe&kind=action&exec=public&wall_ms=30000&object=allow")"
  eq "bob deploys a bound reader" 201 "$(st -g "${BOB[@]}" -X POST --data-binary @"$OP" "$B/v1/modules?verb=vault/{id}:peek&kind=action&exec=public&wall_ms=30000&object=allow")"
  eq "alice declares secret owner-only" 204 "$(st -g "${A[@]}" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"secret","acl":{"read":["owner"],"write":["owner"]}}]}' "$B/v1/vault/{id}:open/props")"
  readers "$ISO control"

  SHA=$(shasum -a 256 "$WC" | cut -d' ' -f1)
  BLOB=$(find "$DATA" -name "$SHA.wasm" -type f | head -1)
  [ -n "$BLOB" ] && ok "found the declaring verb's blob (${BLOB#"$DATA"/})" || { bad "no blob file for $SHA under $DATA"; stop_host; continue; }
  cp "$BLOB" "$RUN_DIR/blob.orig"

  say "isolation=$ISO: blob file removed"
  rm -f "$BLOB"
  [ "$ISO" = off ] && start_host off  # an in-process server restores once at start
  readers "$ISO removed"
  fenced "$ISO removed" "-"
  writes "$ISO removed"
  reset_secret

  say "isolation=$ISO: blob bytes overwritten"
  printf 'not the component' > "$BLOB"
  [ "$ISO" = off ] && start_host off
  readers "$ISO overwritten"
  fenced "$ISO overwritten" "-"

  say "isolation=$ISO: blob restored"
  cp "$RUN_DIR/blob.orig" "$BLOB"
  start_host "$ISO"
  reset_secret
  eq "$ISO healed: the verb runs again" 200 "$(st "${BOB[@]}" -X POST --data 'a b c' "$B/v1/vault/1:open")"
  readers "$ISO healed"
  stop_host
done

say "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
