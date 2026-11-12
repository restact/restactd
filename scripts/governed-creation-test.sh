#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Governed creation (ADR-0085): a first write at a path NO marked anchor governs
# is refused unless the creating write itself establishes an explicit `$policy`
# (self-anchoring, marked OR unmarked) — closing the ADR-0062 "Retroactivity"
# residual where an ungoverned create is born world-readable and owned by
# whoever got there first.
#
# Runs the host with an HS256 bearer secret + a durable data dir +
# RESTACT_POLICY_INHERITANCE=1 + RESTACT_GOVERNED_CREATION=1, mints alice/bob/
# carol JWTs (via openssl), and asserts on BOTH executor backends (in-process
# and process isolation, ADR-0019), plus a FLAG-OFF leg proving byte-identical
# behavior when the gate itself is disabled (inheritance may still be on):
#   (1) discovery advertises `governed-creation` only when the gate is on;
#   (2) a bare create at a path no anchor covers, with NO $policy in the
#       write, is refused (403) — never the pre-ADR-0085 204;
#   (3) a MARKED self-anchoring create (own $policy, inherit:true) is
#       admitted and becomes a governing anchor for its own subtree;
#   (4) an UNMARKED self-anchoring create (own $policy, no inherit) is
#       admitted but does NOT extend governance to its children;
#   (5) rule 5 (ADR-0062) is unaffected under the gate: a marked anchor still
#       governs exactly as without it — stranger refused (404, absent-
#       indistinguishable), admitted editor creates and owns;
#   (6) FLAG OFF — the same bare-create request that (2) refuses succeeds
#       unconditionally, and the discovery token is absent.
# Also asserts the D2 boot interlock: RESTACT_GOVERNED_CREATION=1 without
# RESTACT_POLICY_INHERITANCE=1 refuses to start.
# No example wasm needed (pure data plane + auth). Run from the repo root:
#   ./scripts/governed-creation-test.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple).
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to mint JWTs"; exit 2; }

SECRET="test-secret-$$-padding-to-32-bytes"
B=localhost:$RESTACT_TEST_PORT
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init governed-creation; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}

# -g (globoff): keep curl from glob-expanding any `{id}` in routes.
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

# start_host [extra KEY=VAL env...] — fresh durable data dir per start.
start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-governed-creation.XXXXXX")"
  env RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

ALICE="$(mint alice)"; BOB="$(mint bob)"; CAROL="$(mint carol)"
AH=(-H "Authorization: Bearer $ALICE")
BH=(-H "Authorization: Bearer $BOB")
CH=(-H "Authorization: Bearer $CAROL")

# suite <backend-label> — the full ADR-0085 matrix with the gate ON.
suite() {
  local m="$1"

  say "[$m] discovery advertises governed-creation when the gate is on"
  body "[$m] feature token present" "governed-creation" "$B/.well-known/restact"

  say "[$m] a bare create at an ungoverned path with no \$policy is refused"
  code "[$m] alice PUT zzz/never/seen (no \$policy) -> 403" 403 -X PUT "${AH[@]}" -H "$JA" -d '{"body":"squat"}' "$B/v1/zzz/never/seen"
  code "[$m] the refused create does not exist" 404 "${AH[@]}" "$B/v1/zzz/never/seen"

  say "[$m] a MARKED self-anchoring create is admitted and governs its subtree"
  code "[$m] alice PUT ws-gc (own \$policy, inherit:true) -> 201" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}' "$B/v1/ws-gc"
  code "[$m] alice PUT ws-gc/child (policy-less, now governed) -> 201" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"body":"under the new anchor"}' "$B/v1/ws-gc/child"
  code "[$m] stranger carol 404 on the new anchor's child" 404 "${CH[@]}" "$B/v1/ws-gc/child"
  code "[$m] admitted editor bob 200 on the new anchor's child" 200 "${BH[@]}" "$B/v1/ws-gc/child"

  say "[$m] an UNMARKED self-anchoring create is admitted but governs only itself"
  code "[$m] alice PUT plain-gc (own \$policy, unmarked, public read) -> 201" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/v1/plain-gc"
  code "[$m] anonymous reads plain-gc (its own public policy took effect)" 200 "$B/v1/plain-gc"
  code "[$m] a policy-less child under plain-gc is STILL a bare ungoverned create -> 403" 403 -X PUT "${BH[@]}" -H "$JA" -d '{"body":"x"}' "$B/v1/plain-gc/child"

  say "[$m] rule 5 (ADR-0062) unaffected — a marked anchor governs exactly as without the gate"
  code "[$m] alice PUT ws-gc2 (marked anchor) -> 201" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}' "$B/v1/ws-gc2"
  code "[$m] stranger carol cannot first-write under the tree (404)" 404 -X PUT "${CH[@]}" -H "$JA" -d '{"body":"sneak"}' "$B/v1/ws-gc2/p1"
  code "[$m] admitted editor bob first-writes under the tree (201)" 201 -X PUT "${BH[@]}" -H "$JA" -d '{"body":"legit"}' "$B/v1/ws-gc2/p1"
  code "[$m] carol still 404 on bob-authored child" 404 "${CH[@]}" "$B/v1/ws-gc2/p1"

  say "[$m] a self-anchoring create above another principal's object is refused 409 ancestor-claim"
  code "[$m] alice creates sq-gc/inner (self-anchoring)" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/v1/sq-gc/inner"
  code "[$m] bob PUT sq-gc as a marked anchor above it -> 409" 409 -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/v1/sq-gc"
  body "[$m] ... with the ancestor-claim code" '"restact_code":"ancestor-claim"' -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/v1/sq-gc"
  code "[$m] the refused anchor does not exist" 404 "${AH[@]}" "$B/v1/sq-gc"
  code "[$m] alice may create the anchor above her own object" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/v1/sq-gc"
}

# off_leg — the gate OFF (inheritance may be on): the same bare-create request
# succeeds unconditionally, and discovery omits the token.
off_leg() {
  say "[gate-off] byte-identical when the gate itself is disabled"
  nbody "[gate-off] feature token absent" "governed-creation" "$B/.well-known/restact"
  code "[gate-off] alice PUT zzz/never/seen (no \$policy) -> 201 (unconditional first-writer-owns)" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"body":"squat"}' "$B/v1/zzz/never/seen"
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }

say "Backend: in-process (gate on)"
start_host RESTACT_POLICY_INHERITANCE=1 RESTACT_GOVERNED_CREATION=1 && suite "in-process"

say "Backend: process isolation (ADR-0019, gate on)"
start_host RESTACT_ISOLATION=process RESTACT_POLICY_INHERITANCE=1 RESTACT_GOVERNED_CREATION=1 && suite "process"

say "Gate OFF leg (in-process, inheritance on)"
start_host RESTACT_POLICY_INHERITANCE=1 && off_leg

say "D2 boot interlock — the gate without inheritance refuses to start"
stop_host
[ -n "$DATA" ] && rm -rf "$DATA"
DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-governed-creation.XXXXXX")"
env RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" RESTACT_GOVERNED_CREATION=1 ./target/debug/restactd >"$LOG" 2>&1 &
BOOT_PID=$!
# Give it a moment to either bind :8080 or exit; a misconfigured process must
# exit non-zero WITHOUT ever answering /healthz.
booted=0
for _ in $(seq 1 30); do
  if ! kill -0 "$BOOT_PID" 2>/dev/null; then break; fi
  if curl -sf "$B/healthz" >/dev/null 2>&1; then booted=1; break; fi
  sleep 0.1
done
if kill -0 "$BOOT_PID" 2>/dev/null; then
  kill "$BOOT_PID" 2>/dev/null; wait "$BOOT_PID" 2>/dev/null
fi
if [ "$booted" = "1" ]; then
  bad "D2: RESTACT_GOVERNED_CREATION=1 without RESTACT_POLICY_INHERITANCE=1 must refuse to boot, but it served /healthz"
else
  wait "$BOOT_PID" 2>/dev/null
  ec=$?
  if [ "$ec" != "0" ]; then
    ok "D2: misconfigured boot refused (exit $ec)"
  else
    bad "D2: process exited 0 without ever serving — expected a non-zero fatal exit"
  fi
  grep -q "RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1" "$LOG" \
    && ok "D2: fatal message names the missing prerequisite" \
    || bad "D2: fatal message did not name RESTACT_POLICY_INHERITANCE ($LOG)"
fi
HOST=
rm -rf "$DATA"; DATA=

echo
if [ "$FAIL" -eq 0 ]; then
  printf '\033[32mALL %d PASSED\033[0m\n' "$PASS"; exit 0
else
  printf '\033[31m%d FAILED\033[0m (%d passed)\n' "$FAIL" "$PASS"; exit 1
fi
