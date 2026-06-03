#!/usr/bin/env bash
# Phase 4 Milestone D — authentication & authorization test (ADR-0017, ADR-0026).
#
# Runs the host with an HS256 bearer secret + a durable data dir, mints test
# JWTs with the same secret (via openssl), and exercises the MOO execute policy:
# public verbs are open; an owner-only verb admits only its owner; anonymous and
# wrong-subject callers are refused (401 / 403); the policy survives a restart.
# Finally it restarts with a trusted forwarded-identity header configured and
# checks that header establishes the principal and wins over a concurrent bearer
# (the ordered identity chain, ADR-0026 Phase 1).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to mint JWTs"; exit 2; }

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
IDENT=examples/identity-probe/target/wasm32-wasip1/release/identity_probe.wasm
SECRET="test-secret-$$"
DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-auth.XXXXXX")"
LOG="${TMPDIR:-/tmp}/restact-auth.log"
PASS=0; FAIL=0; HOST=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; rm -rf "$DATA"; }
trap cleanup EXIT

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}

start_host() {
  RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" \
    ./target/debug/restact-host >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:8080/healthz >/dev/null 2>&1 && return 0; sleep 0.1; done
  return 1
}
start_host_trusted() { # like start_host, plus a trusted forwarded-identity header (ADR-0026)
  RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" \
    RESTACT_TRUSTED_IDENTITY_HEADER="X-Forwarded-User" \
    ./target/debug/restact-host >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:8080/healthz >/dev/null 2>&1 && return 0; sleep 0.1; done
  return 1
}
stop_host() { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; HOST=; }

# code <desc> <want> <curl-args...>
code() {
  local desc="$1" want="$2"; shift 2
  local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"
  [ "$c" = "$want" ] && ok "$desc (HTTP $c)" || bad "$desc — wanted $want, got $c"
}

# body <desc> <want-substr> <curl-args...> — assert the response body contains <want>
body() {
  local desc="$1" want="$2"; shift 2
  local out; out="$(curl -gs "$@")"
  case "$out" in *"$want"*) ok "$desc (body ~ '$want')";; *) bad "$desc — body '$out' lacks '$want'";; esac
}

B=localhost:8080

say "Build + start host (HS256 auth, data dir $DATA)"
cargo build -p restact-host >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
( cd examples/demo && cargo component build --release >/dev/null 2>&1 ) || { echo "demo build failed"; exit 2; }
( cd examples/identity-probe && cargo component build --release >/dev/null 2>&1 ) || { echo "identity-probe build failed"; exit 2; }
start_host || { echo "host did not start; see $LOG"; exit 2; }

ALICE="$(mint alice)"
BOB="$(mint bob)"
AH=(-H "Authorization: Bearer $ALICE")
BH=(-H "Authorization: Bearer $BOB")

say "Public verb (default policy: execute=public)"
code "upload pub:op (alice)"        201 "${AH[@]}" -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=pub:op"
code "anonymous invokes public"     200 -X POST --data-binary 'echo hi' "$B/v1/pub:op"
code "invalid token -> 401"         401 -H "Authorization: Bearer not.a.jwt" -X POST --data-binary 'echo hi' "$B/v1/pub:op"

say "Owner-only verb (execute=owner, owner=alice)"
code "upload secret:op owner=alice" 201 "${AH[@]}" -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=secret:op&exec=owner"
code "anonymous -> 401"             401 -X POST --data-binary 'echo hi' "$B/v1/secret:op"
code "bob (not owner) -> 403"       403 "${BH[@]}" -X POST --data-binary 'echo hi' "$B/v1/secret:op"
code "alice (owner) -> 200"         200 "${AH[@]}" -X POST --data-binary 'echo hi' "$B/v1/secret:op"

say "Caller identity: a verb reads its runs-as-caller (ADR-0027, ambient)"
code "upload who:me (alice, public exec)" 201 "${AH[@]}" -X POST --data-binary @"$IDENT" "$B/v1/modules?verb=who:me"
body "alice sees her subject"       "alice"     "${AH[@]}" -X POST --data-binary 'whoami' "$B/v1/who:me"
body "anonymous sees 'anonymous'"   "anonymous" -X POST --data-binary 'whoami' "$B/v1/who:me"
body "alice is not anonymous"       "false"     "${AH[@]}" -X POST --data-binary 'anon'   "$B/v1/who:me"
body "anonymous is anonymous"       "true"      -X POST --data-binary 'anon'   "$B/v1/who:me"
# Forwarded-identity precedence is covered in the trusted-header section below.

say "Management plane: read public, write owner-gated (F-1)"
code "anonymous GET code (read public) -> 200" 200 -X GET "$B/v1/secret:op/code"
code "anonymous PUT code -> 401"    401 -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/v1/secret:op/code"
code "bob PUT code -> 403"          403 "${BH[@]}" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/v1/secret:op/code"
code "alice PUT code -> 204"        204 "${AH[@]}" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/v1/secret:op/code"
stop_host

say "Restart — policy + ownership persist (ADR-0016 + ADR-0017)"
start_host || { echo "host did not restart; see $LOG"; exit 2; }
code "after restart anonymous -> 401" 401 -X POST --data-binary 'echo hi' "$B/v1/secret:op"
code "after restart alice -> 200"     200 "${AH[@]}" -X POST --data-binary 'echo hi' "$B/v1/secret:op"
stop_host

say "Trusted forwarded-identity header (ADR-0026, Phase 1): X-Forwarded-User"
start_host_trusted || { echo "host did not restart with trusted header; see $LOG"; exit 2; }
FU=(-H "X-Forwarded-User: alice")     # the perimeter proxy forwards the subject
FUB=(-H "X-Forwarded-User: bob")
code "forwarded alice (owner) -> 200"        200 "${FU[@]}"  -X POST --data-binary 'echo hi' "$B/v1/secret:op"
code "forwarded bob (not owner) -> 403"      403 "${FUB[@]}" -X POST --data-binary 'echo hi' "$B/v1/secret:op"
code "no identity header -> 401"             401 -X POST --data-binary 'echo hi' "$B/v1/secret:op"
# Precedence (ADR-0026): the trusted header is consulted before the bearer path,
# so it wins even when a valid token for a different subject is also presented.
code "forwarded alice + bearer bob -> 200"   200 "${FU[@]}"  "${BH[@]}" -X POST --data-binary 'echo hi' "$B/v1/secret:op"
code "forwarded bob + bearer alice -> 403"   403 "${FUB[@]}" "${AH[@]}" -X POST --data-binary 'echo hi' "$B/v1/secret:op"
# The forwarded-header principal also flows into the ambient caller identity.
body "forwarded alice sees subject"          "alice" "${FU[@]}" -X POST --data-binary 'whoami' "$B/v1/who:me"
stop_host

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
