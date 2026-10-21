#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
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
# MIN-16: the active (pinned) toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to mint JWTs"; exit 2; }

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
IDENT=examples/identity-probe/target/wasm32-wasip1/release/identity_probe.wasm
SECRET="test-secret-$$-padding-to-32-bytes"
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
mint_claims() { # mint_claims <extra-json> -> HS256 JWT with {sub:"svc",exp,<extra>}
  local extra="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"svc\",\"exp\":$exp,$extra}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}

start_host() {
  # ADR-0113: an authenticated host defaults to strict; this script's fixtures deploy onto absent objects, so pin implicit (measured: 409 on every deploy otherwise)
  RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" \
    ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0; sleep 0.1; done
  return 1
}
start_host_trusted() { # like start_host, plus a trusted forwarded-identity header (ADR-0026)
  RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" \
    RESTACT_TRUSTED_IDENTITY_HEADER="X-Forwarded-User" \
    ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0; sleep 0.1; done
  return 1
}
start_host_strict_binding() { # like start_host, plus strict object-binding (ADR-0030) — for the
  # ADR-0089 amendment (2026-08-12): rollback's ancestor-ownership exemption.
  RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" \
    RESTACT_OBJECT_BINDING=strict \
    ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0; sleep 0.1; done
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

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 408 a deploy-and-call (restact#342)

say "Build + start host (HS256 auth, data dir $DATA)"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
( cd examples/demo && cargo component build --release >/dev/null 2>&1 ) || { echo "demo build failed"; exit 2; }
( cd examples/identity-probe && cargo component build --release >/dev/null 2>&1 ) || { echo "identity-probe build failed"; exit 2; }
start_host || { echo "host did not start; see $LOG"; exit 2; }

ALICE="$(mint alice)"
BOB="$(mint bob)"
AH=(-H "Authorization: Bearer $ALICE")
BH=(-H "Authorization: Bearer $BOB")

say "Public verb (exec=public opt-in; born policy is owner-only, ADR-0108)"
code "upload pub:op (alice)"        201 "${AH[@]}" -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=pub:op&exec=public&$WALL"
code "anonymous invokes public"     200 -X POST --data-binary 'echo hi' "$B/v1/pub:op"
code "invalid token -> 401"         401 -H "Authorization: Bearer not.a.jwt" -X POST --data-binary 'echo hi' "$B/v1/pub:op"

say "Owner-only verb (execute=owner, owner=alice)"
code "upload secret:op owner=alice" 201 "${AH[@]}" -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=secret:op&exec=owner&$WALL"
code "anonymous -> 401"             401 -X POST --data-binary 'echo hi' "$B/v1/secret:op"
code "bob (not owner) -> 403"       403 "${BH[@]}" -X POST --data-binary 'echo hi' "$B/v1/secret:op"
code "alice (owner) -> 200"         200 "${AH[@]}" -X POST --data-binary 'echo hi' "$B/v1/secret:op"

say "Canonical verb-policy matchers (ADR-0007 / ADR-0032): role:/group: OR-lists"
EDITOR="$(mint_claims '"roles":["editor"]')"
ADMIN="$(mint_claims '"roles":["admin"]')"
VIEWER="$(mint_claims '"roles":["viewer"]')"
GROUP="$(mint_claims '"groups":["platform"]')"
EDH=(-H "Authorization: Bearer $EDITOR"); ADH=(-H "Authorization: Bearer $ADMIN")
VWH=(-H "Authorization: Bearer $VIEWER"); GPH=(-H "Authorization: Bearer $GROUP")
code "upload rich:op (alice owns)" 201 "${AH[@]}" -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=rich:op&$WALL"
# Re-policy execute to an OR-list of role matchers (alice owns write).
code "PUT policy execute=[role:editor,role:admin] -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":["role:editor","role:admin"]}' "$B/v1/rich:op/policy"
code "editor invokes -> 200"        200 "${EDH[@]}" -X POST --data-binary 'echo hi' "$B/v1/rich:op"
code "admin invokes -> 200"         200 "${ADH[@]}" -X POST --data-binary 'echo hi' "$B/v1/rich:op"
code "viewer (wrong role) -> 403"   403 "${VWH[@]}" -X POST --data-binary 'echo hi' "$B/v1/rich:op"
code "owner w/o role -> 403"        403 "${AH[@]}"  -X POST --data-binary 'echo hi' "$B/v1/rich:op"
body "GET policy shows the list"    "role:editor" "${AH[@]}" -X GET "$B/v1/rich:op/policy"
# group: matcher — a group member may invoke.
code "PUT policy execute=group:platform -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":"group:platform"}' "$B/v1/rich:op/policy"
code "group member invokes -> 200"  200 "${GPH[@]}" -X POST --data-binary 'echo hi' "$B/v1/rich:op"
code "non-member (editor) -> 403"   403 "${EDH[@]}" -X POST --data-binary 'echo hi' "$B/v1/rich:op"
# MIN-17: the remaining canonical matchers — scope: (space-delimited `scope` claim),
# claim:<k>=<v> (a scalar claim equals a value), and sub:<id> (a specific subject).
SCOPED="$(mint_claims '"scope":"verbs:run verbs:read"')"
TIER="$(mint_claims '"tier":"gold"')"
SCH=(-H "Authorization: Bearer $SCOPED"); TIH=(-H "Authorization: Bearer $TIER")
# scope: matcher — a token bearing the OAuth scope may invoke.
code "PUT policy execute=scope:verbs:run -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":"scope:verbs:run"}' "$B/v1/rich:op/policy"
code "scoped token invokes -> 200"  200 "${SCH[@]}" -X POST --data-binary 'echo hi' "$B/v1/rich:op"
code "no-scope (editor) -> 403"     403 "${EDH[@]}" -X POST --data-binary 'echo hi' "$B/v1/rich:op"
# claim:<k>=<v> matcher — a scalar claim equals a value.
code "PUT policy execute=claim:tier=gold -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":"claim:tier=gold"}' "$B/v1/rich:op/policy"
code "matching claim invokes -> 200" 200 "${TIH[@]}" -X POST --data-binary 'echo hi' "$B/v1/rich:op"
code "wrong claim (editor) -> 403"   403 "${EDH[@]}" -X POST --data-binary 'echo hi' "$B/v1/rich:op"
# sub:<id> matcher — a specific subject.
code "PUT policy execute=sub:bob -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":"sub:bob"}' "$B/v1/rich:op/policy"
code "bob (sub matches) invokes -> 200" 200 "${BH[@]}" -X POST --data-binary 'echo hi' "$B/v1/rich:op"
code "alice (wrong sub) -> 403"         403 "${AH[@]}" -X POST --data-binary 'echo hi' "$B/v1/rich:op"
# Strict parse: an unknown matcher or empty list is a 400.
code "PUT policy bad matcher -> 400" 400 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":["team:x"]}' "$B/v1/rich:op/policy"
code "PUT policy empty list -> 400"  400 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":[]}' "$B/v1/rich:op/policy"

say "Caller identity: a verb reads its runs-as-caller (ADR-0027, ambient)"
code "upload who:me (alice, public exec)" 201 "${AH[@]}" -X POST --data-binary @"$IDENT" "$B/v1/modules?verb=who:me&exec=public&$WALL"
body "alice sees her subject"       "alice"     "${AH[@]}" -X POST --data-binary 'whoami' "$B/v1/who:me"
body "anonymous sees 'anonymous'"   "anonymous" -X POST --data-binary 'whoami' "$B/v1/who:me"
body "alice is not anonymous"       "false"     "${AH[@]}" -X POST --data-binary 'anon'   "$B/v1/who:me"
body "anonymous is anonymous"       "true"      -X POST --data-binary 'anon'   "$B/v1/who:me"
# identity.groups() (ADR-0027 addendum): the JWT `groups` claim is verb-visible.
body "group token sees its groups"  "platform"  "${GPH[@]}" -X POST --data-binary 'groups' "$B/v1/who:me"
# Forwarded-identity precedence is covered in the trusted-header section below.

say "Management plane: read public, write owner-gated (F-1)"
code "anonymous GET code (born read owner-only) -> 401" 401 -X GET "$B/v1/secret:op/code"
code "alice GET code (owner) -> 200" 200 "${AH[@]}" -X GET "$B/v1/secret:op/code"
code "anonymous PUT code -> 401"    401 -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/v1/secret:op/code"
code "bob PUT code -> 403"          403 "${BH[@]}" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/v1/secret:op/code"
code "alice PUT code -> 204"        204 "${AH[@]}" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/v1/secret:op/code"

say "Redeploy honors the write ACL (ADR-0060)"
code "upload redeploy:op (alice owns)" 201 "${AH[@]}" -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=redeploy:op&$WALL"
code "bob re-POST (no write grant) -> 403" 403 "${BH[@]}" -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=redeploy:op&$WALL"
code "alice opens write to sub:bob -> 204" 204 "${AH[@]}" -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"write":["owner","sub:bob"]}' "$B/v1/redeploy:op/policy"
code "bob re-POST (write-grantee) -> 201" 201 "${BH[@]}" -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=redeploy:op&$WALL"
body "policy GET still owner alice"  "\"owner\":\"alice\"" "${AH[@]}" -X GET "$B/v1/redeploy:op/policy"
code "bob PUT :policy (manage, owner-only) -> 403" 403 "${BH[@]}" -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"execute":"public"}' "$B/v1/redeploy:op/policy"
code "bob DELETE :code (manage, owner-only) -> 403" 403 "${BH[@]}" -X DELETE "$B/v1/redeploy:op/code"

# PR #71 security review item 12: the draft's MUST-level text for
# :verb/history and :verb/rollback needs black-box auth coverage, not just
# in-crate tests — mirroring ADR-0060's own precedent (its "Redeploy honors
# the write ACL" section immediately above this one).
say "Verb deployment history and rollback (ADR-0089)"
code "upload hist:op (alice owns)"  201 "${AH[@]}" -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=hist:op&$WALL"
DEMO_SHA="$(shasum -a 256 "$DEMO" | awk '{print $1}')"
code "alice PUT code v2 (identity-probe) -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/wasm' --data-binary @"$IDENT" "$B/v1/hist:op/code"
code "anonymous GET history -> 401"        401 -X GET "$B/v1/hist:op/history"
code "bob GET history (write-gated, no grant) -> 403" 403 "${BH[@]}" -X GET "$B/v1/hist:op/history"
body "alice GET history names the superseded sha256" "$DEMO_SHA" "${AH[@]}" -X GET "$B/v1/hist:op/history"
code "anonymous POST rollback -> 401"      401 -X POST -H 'Content-Type: application/json' \
  --data-binary "{\"sha256\":\"$DEMO_SHA\"}" "$B/v1/hist:op/rollback"
code "bob POST rollback (no write grant) -> 403" 403 "${BH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary "{\"sha256\":\"$DEMO_SHA\"}" "$B/v1/hist:op/rollback"
STALE="$(printf '0%.0s' $(seq 1 64))"
code "stale echo (not a ring entry) -> 409" 409 "${AH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary "{\"sha256\":\"$STALE\"}" "$B/v1/hist:op/rollback"
code "alice POST rollback (valid echo) -> 204" 204 "${AH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary "{\"sha256\":\"$DEMO_SHA\"}" "$B/v1/hist:op/rollback"
code "GET code after rollback -> 200"       200 "${AH[@]}" -X GET "$B/v1/hist:op/code"

# Black-box coverage for the new mint endpoint + enforcement gate, mirroring
# the verb-history section's own precedent immediately above (real host
# binary + curl, not just in-crate tests).
say "Path-scoped sub-tokens (ADR-0092)"
command -v jq >/dev/null 2>&1 || { echo "this section needs jq to parse the mint response"; exit 2; }
code "alice creates tok/ws1 (default policy: public read)" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"name":"one"}' "$B/v1/tok/ws1"
code "alice creates tok/ws2, owner-only read" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"secret":"yes","$policy":{"read":["owner"]}}' "$B/v1/tok/ws2"
code "anonymous mint -> 401"        401 -X POST -H 'Content-Type: application/json' \
  --data-binary '{"prefix":"tok/ws1"}' "$B/v1/tokens/sub"
code "bob mint for alice's owner-only ws2 -> 403" 403 "${BH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary '{"prefix":"tok/ws2"}' "$B/v1/tokens/sub"
code "bob mint for a never-created prefix -> 403" 403 "${BH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary '{"prefix":"tok/never"}' "$B/v1/tokens/sub"
SUBTOK_JSON="$(curl -gs "${AH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary '{"prefix":"tok/ws1"}' "$B/v1/tokens/sub")"
SUBTOK="$(printf '%s' "$SUBTOK_JSON" | jq -r '.token')"
case "$SUBTOK_JSON" in
  *'"read_only":true'*) ok "mint response is read_only:true";;
  *) bad "mint response missing read_only:true — got $SUBTOK_JSON";;
esac
[ -n "$SUBTOK" ] && [ "$SUBTOK" != "null" ] && ok "mint returned a token" || bad "no token in $SUBTOK_JSON"
SH=(-H "Authorization: Bearer $SUBTOK")
code "sub-token reads in-scope tok/ws1 -> 200"      200 "${SH[@]}" -X GET "$B/v1/tok/ws1"
code "sub-token reads OUTSIDE its scope -> 403"     403 "${SH[@]}" -X GET "$B/v1/tok/ws2"
code "sub-token WRITE, even in-scope -> 403"        403 "${SH[@]}" -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"name":"changed"}' "$B/v1/tok/ws1"
code "sub-token DELETE, even in-scope -> 403"       403 "${SH[@]}" -X DELETE "$B/v1/tok/ws1"
code "sub-token cannot deploy a verb -> 403"        403 "${SH[@]}" -X POST --data-binary @"$DEMO" \
  "$B/v1/modules?verb=tok/ws1:op&$WALL"
code "sub-token cannot mint a further sub-token -> 403" 403 "${SH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary '{"prefix":"tok/ws1"}' "$B/v1/tokens/sub"
code "sub-token cannot list the object collection -> 403" 403 "${SH[@]}" -X GET "$B/v1"
# The underlying object is untouched by every refused sub-token mutation.
body "tok/ws1 unchanged after refused writes" '"name":"one"' "${AH[@]}" -X GET "$B/v1/tok/ws1"

# ---- v1 amendment: security fix pass (post-merge adversarial review) ------
# The findings below close a structural gap: the ORIGINAL enforcement gate
# checked only HTTP method + object-path prefix, so verb invocation and the
# management plane (which live BELOW that gate) were never confined at all.
code "alice deploys tok/ws1:echo as a FUNCTION" 201 "${AH[@]}" -X POST --data-binary @"$DEMO" \
  "$B/v1/modules?verb=tok/ws1:echo&kind=function&$WALL"
code "alice invokes tok/ws1:echo -> 200 (sanity)" 200 "${AH[@]}" -X GET "$B/v1/tok/ws1:echo?input=echo%20hi"
code "C1: sub-token CANNOT invoke a verb, even in-scope, even GET" 403 "${SH[@]}" -X GET \
  "$B/v1/tok/ws1:echo?input=echo%20hi"
code "H3: sub-token cannot read :verb/history, even in-scope" 403 "${SH[@]}" -X GET "$B/v1/tok/ws1:echo/history"
code "L14: sub-token cannot read :verb/code, even in-scope" 403 "${SH[@]}" -X GET "$B/v1/tok/ws1:echo/code"
code "L13: sub-token cannot read ?meta=policy, even in-scope" 403 "${SH[@]}" -X GET "$B/v1/tok/ws1?meta=policy"
code "sub-token cannot read :verb/policy either, even in-scope" 403 "${SH[@]}" -X GET \
  "$B/v1/tok/ws1:echo/policy"
code "L11: sub-token in-scope HEAD -> 200" 200 "${SH[@]}" -X HEAD "$B/v1/tok/ws1"
code "L11: sub-token out-of-scope HEAD -> 403" 403 "${SH[@]}" -X HEAD "$B/v1/tok/ws2"
code "ordinary HEAD -> 200" 200 "${AH[@]}" -X HEAD "$B/v1/tok/ws1"

# M4: a sibling that merely shares a byte prefix (tok/ws1 vs tok/ws10) must
# NOT be admitted by a scope minted for tok/ws1 — a plain `starts_with` would
# leak it.
code "alice creates tok/ws10 (a SIBLING of tok/ws1, not a descendant)" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"name":"ten"}' "$B/v1/tok/ws10"
code "M4: sub-token scoped to tok/ws1 denied on sibling tok/ws10" 403 "${SH[@]}" -X GET "$B/v1/tok/ws10"

# M7: an ORDINARY bearer whose `aud` claim is a spec-legal ARRAY (RFC 7519
# §4.1.3) must still authenticate — a scalar-only `aud` type previously 401ed
# it outright, unrelated to sub-tokens entirely.
ARRAY_AUD_TOK="$(mint_claims '"aud":["api","other-service"]')"
code "M7: ordinary bearer with ARRAY aud still authenticates -> 204" 204 \
  -H "Authorization: Bearer $ARRAY_AUD_TOK" -H 'Content-Type: application/json' \
  -X PUT --data-binary '{"k":"v"}' "$B/v1/arrayaud/1"
stop_host

say "Rollback's ancestor-ownership exemption under strict object-binding (ADR-0089 amendment 2026-08-12)"
start_host_strict_binding || { echo "host did not start under strict object-binding; see $LOG"; exit 2; }
code "alice creates rbstrict/one (strict binding needs the object first)" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"title":"x"}' "$B/v1/rbstrict/one"
code "alice deploys rbstrict/one:v -> 201" 201 "${AH[@]}" -X POST --data-binary @"$DEMO" \
  "$B/v1/modules?verb=rbstrict/one:v&kind=action&$WALL"
code "alice PUT code v2 (identity-probe), giving history an entry -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/wasm' --data-binary @"$IDENT" "$B/v1/rbstrict/one:v/code"
code "alice grants bob an ordinary (non-public) write grant on the verb -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"write":["owner","sub:bob"]}' "$B/v1/rbstrict/one:v/policy"
# The live-confirmed finding (tabularasa M19 T19.40): bob owns neither the
# object nor the verb, but holds a write grant — rollback must succeed under
# strict object-binding, not 403 on the ancestor-ownership check.
code "bob POST rollback (write-granted, non-owner, strict binding) -> 204" 204 "${BH[@]}" -X POST \
  -H 'Content-Type: application/json' --data-binary "{\"sha256\":\"$DEMO_SHA\"}" "$B/v1/rbstrict/one:v/rollback"
# The exemption must NOT leak to a real deploy on the same verb/caller.
code "bob PUT code (write-granted, non-owner, strict binding) still -> 403" 403 "${BH[@]}" -X PUT \
  -H 'Content-Type: application/wasm' --data-binary @"$IDENT" "$B/v1/rbstrict/one:v/code"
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

# ---- Reserved external subjects (restact#325) -----------------------------------
# A subject from the trusted header may not carry a reserved prefix, a colon or
# interior whitespace; HS256 may mint any of those; a control character is refused
# everywhere; a bad value of either variable stops the host at boot. Run in-process
# and under process isolation.
start_host_rxs() { # start_host_rxs <extra VAR=val ...>
  env RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" RESTACT_DEMO_WASM="$DEMO" \
    RESTACT_TRUSTED_IDENTITY_HEADER="X-Forwarded-User" "$@" \
    ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0; kill -0 "$HOST" 2>/dev/null || return 1; sleep 0.1; done
  return 1
}
rxs_put() { # rxs_put <path> <curl-args...> -> HTTP status
  local p="$1"; shift
  curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'Content-Type: application/json' --data-binary '{"k":"v"}' "$@" "$B/v1/$p"
}
rxs_block() { # rxs_block <label> <extra VAR=val ...>
  local lbl="$1"; shift
  say "Reserved external subjects ($lbl): trusted header, prefix agent:"
  start_host_rxs RESTACT_RESERVED_SUBJECT_PREFIXES="agent:" "$@" || { echo "host did not start for the reserved-subject block; see $LOG"; exit 2; }
  grep -qE 'reserved.*agent:|agent:.*reserved' "$LOG" && ok "$lbl: boot line states the reserved prefix" || bad "$lbl: no boot line naming the reserved prefix"
  [ "$(rxs_put rxs/alice -H 'X-Forwarded-User: alice')" = 204 ] && ok "$lbl: ordinary header subject is served" || bad "$lbl: ordinary header subject refused"
  for v in 'agent:ws:slug' 'repo:o/r:x' 'alice smith'; do
    c="$(rxs_put rxs/refused -H "X-Forwarded-User: $v")"
    [ "$c" = 401 ] && ok "$lbl: header '$v' -> 401" || bad "$lbl: header '$v' wanted 401, got $c"
  done
  code "$lbl: a refused header created nothing" 404 -H "Authorization: Bearer $(mint reader)" "$B/v1/rxs/refused"
  c="$(rxs_put rxs/agent -H "Authorization: Bearer $(mint agent:ws:slug)")"
  [ "$c" = 204 ] && ok "$lbl: HS256 may mint the reserved namespace" || bad "$lbl: HS256 agent:ws:slug wanted 204, got $c"
  body "$lbl: provenance shows the HS256 agent subject" '"agent:ws:slug"' -H "Authorization: Bearer $(mint agent:ws:slug)" "$B/v1/rxs/agent?meta=provenance"
  c="$(rxs_put rxs/spaced -H "Authorization: Bearer $(mint 'alice smith')")"
  [ "$c" = 204 ] && ok "$lbl: HS256 is exempt from the whitespace rule" || bad "$lbl: HS256 'alice smith' wanted 204, got $c"
  c="$(rxs_put rxs/ctl -H "Authorization: Bearer $(mint 'al\u0000ice')")"
  [ "$c" = 401 ] && ok "$lbl: HS256 control character -> 401" || bad "$lbl: HS256 NUL subject wanted 401, got $c"
  grep -q 'reserved-prefix' "$LOG" && ok "$lbl: refusal log names the rule class" || bad "$lbl: no refusal log line with the rule class"
  ! grep -q 'ws:slug' "$LOG" && ok "$lbl: the log never holds the subject" || bad "$lbl: the log holds part of a refused subject"
  stop_host

  say "Reserved external subjects ($lbl): RESTACT_EXTERNAL_SUBJECT_ALLOW=colon"
  start_host_rxs RESTACT_RESERVED_SUBJECT_PREFIXES="agent:" RESTACT_EXTERNAL_SUBJECT_ALLOW=colon "$@" || { echo "host did not start (allow=colon); see $LOG"; exit 2; }
  c="$(rxs_put rxs/repo -H 'X-Forwarded-User: repo:o/r:x')"
  [ "$c" = 204 ] && ok "$lbl: allow=colon admits a colon subject" || bad "$lbl: allow=colon, repo:o/r:x wanted 204, got $c"
  c="$(rxs_put rxs/refused2 -H 'X-Forwarded-User: agent:ws:slug')"
  [ "$c" = 401 ] && ok "$lbl: allow=colon keeps the reserved prefix" || bad "$lbl: allow=colon, agent:ws:slug wanted 401, got $c"
  c="$(rxs_put rxs/refused3 -H 'X-Forwarded-User: alice smith')"
  [ "$c" = 401 ] && ok "$lbl: allow=colon keeps the whitespace rule" || bad "$lbl: allow=colon, 'alice smith' wanted 401, got $c"
  stop_host
}
rxs_block "in-process"
rxs_block "process isolation" RESTACT_ISOLATION=process

say "Reserved external subjects: a bad value stops the host at boot"
for bad_env in 'RESTACT_RESERVED_SUBJECT_PREFIXES=agent :' 'RESTACT_EXTERNAL_SUBJECT_ALLOW=colons'; do
  if start_host_rxs "$bad_env"; then
    bad "$bad_env: the host booted"; stop_host
  else
    wait "$HOST" 2>/dev/null; HOST=
    grep -q 'fatal:' "$LOG" && ok "$bad_env: boot refused with a fatal line" || bad "$bad_env: exited without a fatal line"
  fi
done

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
