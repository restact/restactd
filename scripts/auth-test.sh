#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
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
run_dir_init auth
LOG="$RUN_DIR/host.log"
PASS=0; FAIL=0; HOST=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
# A verb reads a principal as a pairwise identifier, not the real subject (ADR-0173 D4): relations, not literals.
is_pw() { [[ "$2" =~ ^[A-Za-z0-9_-]{43}$ ]] && ok "$1" || bad "$1 — '$2' is not a pairwise identifier"; }
cleanup() { local rc=$?; [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; rm -rf "$DATA"; run_dir_finish "$rc"; }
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
  RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" \
    ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0; sleep 0.1; done
  return 1
}
start_host_trusted() { # like start_host, plus a trusted forwarded-identity header (ADR-0026)
  RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" \
    RESTACT_TRUSTED_IDENTITY_HEADER="X-Forwarded-User" \
    ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0; sleep 0.1; done
  return 1
}
start_host_strict_binding() { # like start_host, plus strict object-binding (ADR-0030) — for the
  # ADR-0089 D4: rollback's ancestor-ownership exemption.
  env RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" \
    RESTACT_OBJECT_BINDING=strict "$@" \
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

nbody() { # nbody <desc> <forbidden-substr> <curl-args...>
  local desc="$1" nope="$2"; shift 2
  local out; out="$(curl -gs "$@")"
  case "$out" in *"$nope"*) bad "$desc — '$nope' unexpectedly in '$out'";; *) ok "$desc";; esac
}

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)

say "Build + start host (HS256 auth, data dir $DATA)"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest component demo || { echo "demo build failed"; exit 2; }
build_guest component identity-probe || { echo "identity-probe build failed"; exit 2; }
build_guest component obj-probe || { echo "obj-probe build failed"; exit 2; }
start_host || { echo "host did not start; see $LOG"; exit 2; }

ALICE="$(mint alice)"
BOB="$(mint bob)"
AH=(-H "Authorization: Bearer $ALICE")
BH=(-H "Authorization: Bearer $BOB")

say "Public verb (exec=public opt-in; born policy is owner-only, ADR-0108)"
code "upload pub:op (alice)"        201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=pub:op&kind=action&exec=public&$WALL"
code "anonymous invokes public"     200 -X POST --data-binary 'echo hi' "$B/act/pub:op"
code "invalid token -> 401"         401 -H "Authorization: Bearer not.a.jwt" -X POST --data-binary 'echo hi' "$B/act/pub:op"

say "Owner-only verb (execute=owner, owner=alice)"
code "upload secret:op owner=alice" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=secret:op&kind=action&exec=owner&$WALL"
code "anonymous -> 401"             401 -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "bob (not owner) -> 403"       403 "${BH[@]}" -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "alice (owner) -> 200"         200 "${AH[@]}" -X POST --data-binary 'echo hi' "$B/act/secret:op"

say "Canonical verb-policy matchers (ADR-0007 / ADR-0032): role:/group: OR-lists"
EDITOR="$(mint_claims '"roles":["editor"]')"
ADMIN="$(mint_claims '"roles":["admin"]')"
VIEWER="$(mint_claims '"roles":["viewer"]')"
GROUP="$(mint_claims '"groups":["platform"]')"
EDH=(-H "Authorization: Bearer $EDITOR"); ADH=(-H "Authorization: Bearer $ADMIN")
VWH=(-H "Authorization: Bearer $VIEWER"); GPH=(-H "Authorization: Bearer $GROUP")
code "upload rich:op (alice owns)" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=rich:op&kind=action&$WALL"
# Re-policy execute to an OR-list of role matchers (alice owns write).
code "PUT policy execute=[role:editor,role:admin] -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":["role:editor","role:admin"]}' "$B/act/rich:op/policy"
code "editor invokes -> 200"        200 "${EDH[@]}" -X POST --data-binary 'echo hi' "$B/act/rich:op"
code "admin invokes -> 200"         200 "${ADH[@]}" -X POST --data-binary 'echo hi' "$B/act/rich:op"
code "viewer (wrong role) -> 403"   403 "${VWH[@]}" -X POST --data-binary 'echo hi' "$B/act/rich:op"
code "owner w/o role -> 403"        403 "${AH[@]}"  -X POST --data-binary 'echo hi' "$B/act/rich:op"
body "GET policy shows the list"    "role:editor" "${AH[@]}" -X GET "$B/act/rich:op/policy"
# group: matcher — a group member may invoke.
code "PUT policy execute=group:platform -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":"group:platform"}' "$B/act/rich:op/policy"
code "group member invokes -> 200"  200 "${GPH[@]}" -X POST --data-binary 'echo hi' "$B/act/rich:op"
code "non-member (editor) -> 403"   403 "${EDH[@]}" -X POST --data-binary 'echo hi' "$B/act/rich:op"
# MIN-17: the remaining canonical matchers — scope: (space-delimited `scope` claim),
# claim:<k>=<v> (a scalar claim equals a value), and sub:<id> (a specific subject).
SCOPED="$(mint_claims '"scope":"verbs:run verbs:read"')"
TIER="$(mint_claims '"tier":"gold"')"
SCH=(-H "Authorization: Bearer $SCOPED"); TIH=(-H "Authorization: Bearer $TIER")
# scope: matcher — a token bearing the OAuth scope may invoke.
code "PUT policy execute=scope:verbs:run -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":"scope:verbs:run"}' "$B/act/rich:op/policy"
code "scoped token invokes -> 200"  200 "${SCH[@]}" -X POST --data-binary 'echo hi' "$B/act/rich:op"
code "no-scope (editor) -> 403"     403 "${EDH[@]}" -X POST --data-binary 'echo hi' "$B/act/rich:op"
# claim:<k>=<v> matcher — a scalar claim equals a value.
code "PUT policy execute=claim:tier=gold -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":"claim:tier=gold"}' "$B/act/rich:op/policy"
code "matching claim invokes -> 200" 200 "${TIH[@]}" -X POST --data-binary 'echo hi' "$B/act/rich:op"
code "wrong claim (editor) -> 403"   403 "${EDH[@]}" -X POST --data-binary 'echo hi' "$B/act/rich:op"
# sub:<id> matcher — a specific subject.
code "PUT policy execute=sub:bob -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":"sub:bob"}' "$B/act/rich:op/policy"
code "bob (sub matches) invokes -> 200" 200 "${BH[@]}" -X POST --data-binary 'echo hi' "$B/act/rich:op"
code "alice (wrong sub) -> 403"         403 "${AH[@]}" -X POST --data-binary 'echo hi' "$B/act/rich:op"
# Strict parse: an unknown matcher or empty list is a 400.
code "PUT policy bad matcher -> 400" 400 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":["team:x"]}' "$B/act/rich:op/policy"
code "PUT policy empty list -> 400"  400 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"execute":[]}' "$B/act/rich:op/policy"

say "Caller identity: a verb reads its runs-as-caller (ADR-0027, ambient)"
code "upload who:me (alice, public exec)" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$IDENT" "$B/act/modules?verb=who:me&kind=action&exec=public&$WALL"
WA="$(curl -gs "${AH[@]}" -X POST --data-binary 'whoami' "$B/act/who:me")"; WB="$(curl -gs "${BH[@]}" -X POST --data-binary 'whoami' "$B/act/who:me")"
is_pw "alice sees a pairwise subject" "$WA"
is_pw "bob sees a pairwise subject" "$WB"
[ "$WA" != "$WB" ] && ok "alice and bob read different identifiers" || bad "alice and bob read the same identifier '$WA'"
body "anonymous sees 'anonymous'"   "anonymous" -X POST --data-binary 'whoami' "$B/act/who:me"
body "alice is not anonymous"       "false"     "${AH[@]}" -X POST --data-binary 'anon'   "$B/act/who:me"
body "anonymous is anonymous"       "true"      -X POST --data-binary 'anon'   "$B/act/who:me"
# identity.groups() (ADR-0027 addendum): the JWT `groups` claim is verb-visible.
body "group token sees its groups"  "platform"  "${GPH[@]}" -X POST --data-binary 'groups' "$B/act/who:me"
# Forwarded-identity precedence is covered in the trusted-header section below.

say "Management plane: read public, write owner-gated (F-1)"
code "anonymous GET code (born read owner-only) -> 401" 401 -X GET "$B/act/secret:op/code"
code "alice GET code (owner) -> 200" 200 "${AH[@]}" -X GET "$B/act/secret:op/code"
code "anonymous PUT code -> 401"    401 -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/secret:op/code"
code "bob PUT code -> 403"          403 "${BH[@]}" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/secret:op/code"
code "alice PUT code -> 204"        204 "${AH[@]}" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/secret:op/code"

say "Redeploy honors the write ACL (ADR-0060)"
code "upload redeploy:op (alice owns)" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=redeploy:op&kind=action&$WALL"
code "bob re-POST (no write grant) -> 403" 403 "${BH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=redeploy:op&kind=action&$WALL"
code "alice opens write to sub:bob -> 204" 204 "${AH[@]}" -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"write":["owner","sub:bob"]}' "$B/act/redeploy:op/policy"
code "bob re-POST (write-grantee) -> 201" 201 "${BH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=redeploy:op&kind=action&$WALL"
body "policy GET still owner alice"  "\"owner\":\"alice\"" "${AH[@]}" -X GET "$B/act/redeploy:op/policy"
code "bob PUT :policy (manage, owner-only) -> 403" 403 "${BH[@]}" -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"execute":"public"}' "$B/act/redeploy:op/policy"
code "bob DELETE :code (manage, owner-only) -> 403" 403 "${BH[@]}" -X DELETE "$B/act/redeploy:op/code"

# PR #71 security review item 12: the draft's MUST-level text for
# :verb/history and :verb/rollback needs black-box auth coverage, not just
# in-crate tests — mirroring ADR-0060's own precedent (its "Redeploy honors
# the write ACL" section immediately above this one).
say "Verb deployment history and rollback (ADR-0089)"
code "upload hist:op (alice owns)"  201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hist:op&kind=action&$WALL"
DEMO_SHA="$(shasum -a 256 "$DEMO" | awk '{print $1}')"
code "alice PUT code v2 (identity-probe) -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/wasm' --data-binary @"$IDENT" "$B/act/hist:op/code"
code "anonymous GET history -> 401"        401 -X GET "$B/act/hist:op/history"
code "bob GET history (write-gated, no grant) -> 403" 403 "${BH[@]}" -X GET "$B/act/hist:op/history"
body "alice GET history names the superseded sha256" "$DEMO_SHA" "${AH[@]}" -X GET "$B/act/hist:op/history"
code "anonymous POST rollback -> 401"      401 -X POST -H 'Content-Type: application/json' \
  --data-binary "{\"sha256\":\"$DEMO_SHA\"}" "$B/act/hist:op/rollback"
code "bob POST rollback (no write grant) -> 403" 403 "${BH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary "{\"sha256\":\"$DEMO_SHA\"}" "$B/act/hist:op/rollback"
STALE="$(printf '0%.0s' $(seq 1 64))"
code "stale echo (not a ring entry) -> 409" 409 "${AH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary "{\"sha256\":\"$STALE\"}" "$B/act/hist:op/rollback"
code "alice POST rollback (valid echo) -> 204" 204 "${AH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary "{\"sha256\":\"$DEMO_SHA\"}" "$B/act/hist:op/rollback"
code "GET code after rollback -> 200"       200 "${AH[@]}" -X GET "$B/act/hist:op/code"

# Black-box coverage for the new mint endpoint + enforcement gate, mirroring
# the verb-history section's own precedent immediately above (real host
# binary + curl, not just in-crate tests).
say "Path-scoped sub-tokens (ADR-0092)"
command -v jq >/dev/null 2>&1 || { echo "this section needs jq to parse the mint response"; exit 2; }
code "alice creates tok/ws1 (no \$policy: its owner alone reads it)" 201 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"name":"one"}' "$B/act/tok/ws1"
code "alice creates tok/ws2, owner-only read" 201 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"secret":"yes","$policy":{"read":["owner"]}}' "$B/act/tok/ws2"
code "anonymous mint -> 401"        401 -X POST -H 'Content-Type: application/json' \
  --data-binary '{"prefix":"tok/ws1"}' "$B/act/tokens/sub"
code "bob mint for alice's owner-only ws2 -> 403" 403 "${BH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary '{"prefix":"tok/ws2"}' "$B/act/tokens/sub"
code "bob mint for a never-created prefix -> 403" 403 "${BH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary '{"prefix":"tok/never"}' "$B/act/tokens/sub"
SUBTOK_JSON="$(curl -gs "${AH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary '{"prefix":"tok/ws1"}' "$B/act/tokens/sub")"
SUBTOK="$(printf '%s' "$SUBTOK_JSON" | jq -r '.token')"
case "$SUBTOK_JSON" in
  *'"read_only":true'*) ok "mint response is read_only:true";;
  *) bad "mint response missing read_only:true — got $SUBTOK_JSON";;
esac
[ -n "$SUBTOK" ] && [ "$SUBTOK" != "null" ] && ok "mint returned a token" || bad "no token in $SUBTOK_JSON"
SH=(-H "Authorization: Bearer $SUBTOK")
code "sub-token reads in-scope tok/ws1 -> 200"      200 "${SH[@]}" -X GET "$B/act/tok/ws1"
code "sub-token reads OUTSIDE its scope -> 403"     403 "${SH[@]}" -X GET "$B/act/tok/ws2"
code "sub-token WRITE, even in-scope -> 403"        403 "${SH[@]}" -X PUT -H 'Content-Type: application/json' \
  --data-binary '{"name":"changed"}' "$B/act/tok/ws1"
code "sub-token DELETE, even in-scope -> 403"       403 "${SH[@]}" -X DELETE "$B/act/tok/ws1"
code "sub-token cannot deploy a verb -> 403"        403 "${SH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" \
  "$B/act/modules?verb=tok/ws1:op&kind=action&$WALL"
code "sub-token cannot mint a further sub-token -> 403" 403 "${SH[@]}" -X POST -H 'Content-Type: application/json' \
  --data-binary '{"prefix":"tok/ws1"}' "$B/act/tokens/sub"
code "sub-token cannot list the object collection -> 403" 403 "${SH[@]}" -X GET "$B/act"
# The underlying object is untouched by every refused sub-token mutation.
body "tok/ws1 unchanged after refused writes" '"name":"one"' "${AH[@]}" -X GET "$B/act/tok/ws1"

# ---- ADR-0092 D4: what a sub-token may do ------------------------------------
# The findings below close a structural gap: the ORIGINAL enforcement gate
# checked only HTTP method + object-path prefix, so verb invocation and the
# management plane (which live BELOW that gate) were never confined at all.
code "alice deploys tok/ws1:echo as a FUNCTION" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" \
  "$B/act/modules?verb=tok/ws1:echo&kind=function&$WALL"
code "alice invokes tok/ws1:echo -> 200 (sanity)" 200 "${AH[@]}" -X GET "$B/act/tok/ws1:echo?input=echo%20hi"
code "C1: sub-token CANNOT invoke a verb, even in-scope, even GET" 403 "${SH[@]}" -X GET \
  "$B/act/tok/ws1:echo?input=echo%20hi"
code "H3: sub-token cannot read :verb/history, even in-scope" 403 "${SH[@]}" -X GET "$B/act/tok/ws1:echo/history"
code "L14: sub-token cannot read :verb/code, even in-scope" 403 "${SH[@]}" -X GET "$B/act/tok/ws1:echo/code"
code "L13: sub-token cannot read ?meta=policy, even in-scope" 403 "${SH[@]}" -X GET "$B/act/tok/ws1?meta=policy"
code "sub-token cannot read :verb/policy either, even in-scope" 403 "${SH[@]}" -X GET \
  "$B/act/tok/ws1:echo/policy"
code "L11: sub-token in-scope HEAD -> 200" 200 "${SH[@]}" -X HEAD "$B/act/tok/ws1"
code "L11: sub-token out-of-scope HEAD -> 403" 403 "${SH[@]}" -X HEAD "$B/act/tok/ws2"
code "ordinary HEAD -> 200" 200 "${AH[@]}" -X HEAD "$B/act/tok/ws1"

# M4: a sibling that merely shares a byte prefix (tok/ws1 vs tok/ws10) must
# NOT be admitted by a scope minted for tok/ws1 — a plain `starts_with` would
# leak it.
code "alice creates tok/ws10 (a SIBLING of tok/ws1, not a descendant)" 201 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"name":"ten"}' "$B/act/tok/ws10"
code "M4: sub-token scoped to tok/ws1 denied on sibling tok/ws10" 403 "${SH[@]}" -X GET "$B/act/tok/ws10"

# M7: an ORDINARY bearer whose `aud` claim is a spec-legal ARRAY (RFC 7519
# §4.1.3) must still authenticate — a scalar-only `aud` type previously 401ed
# it outright, unrelated to sub-tokens entirely.
ARRAY_AUD_TOK="$(mint_claims '"aud":["api","other-service"]')"
code "M7: ordinary bearer with ARRAY aud still authenticates -> 201" 201 \
  -H "Authorization: Bearer $ARRAY_AUD_TOK" -H 'Content-Type: application/json' \
  -X PUT --data-binary '{"k":"v"}' "$B/act/arrayaud/1"
stop_host

say "Rollback's ancestor-ownership exemption under strict object-binding (ADR-0089 D4)"
start_host_strict_binding || { echo "host did not start under strict object-binding; see $LOG"; exit 2; }
code "alice creates rbstrict/one (strict binding needs the object first)" 201 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"title":"x","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/rbstrict/one"
code "alice deploys rbstrict/one:v -> 201" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" \
  "$B/act/modules?verb=rbstrict/one:v&kind=action&$WALL"
code "alice PUT code v2 (identity-probe), giving history an entry -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/wasm' --data-binary @"$IDENT" "$B/act/rbstrict/one:v/code"
code "alice grants bob an ordinary (non-public) write grant on the verb -> 204" 204 "${AH[@]}" -X PUT \
  -H 'Content-Type: application/json' --data-binary '{"write":["owner","sub:bob"]}' "$B/act/rbstrict/one:v/policy"
# A live-confirmed finding: bob owns neither the
# object nor the verb, but holds a write grant — rollback must succeed under
# strict object-binding, not 403 on the ancestor-ownership check.
code "bob POST rollback (write-granted, non-owner, strict binding) -> 204" 204 "${BH[@]}" -X POST \
  -H 'Content-Type: application/json' --data-binary "{\"sha256\":\"$DEMO_SHA\"}" "$B/act/rbstrict/one:v/rollback"
# The exemption must NOT leak to a real deploy on the same verb/caller.
code "bob PUT code (write-granted, non-owner, strict binding) still -> 403" 403 "${BH[@]}" -X PUT \
  -H 'Content-Type: application/wasm' --data-binary @"$IDENT" "$B/act/rbstrict/one:v/code"
stop_host

say "Saving code over an inherited verb (strict binding), both backends"
override_block() { # override_block <prefix> [KEY=VAL...]
  local p="$1"; shift
  start_host_strict_binding "$@" || { echo "host did not start under strict object-binding; see $LOG"; exit 2; }
  W_CT='Content-Type: application/wasm'
  OP=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
  code "alice creates $p (bob may add to it)"   201 "${AH[@]}" -X PUT -H 'Content-Type: application/json' -d '{"t":"a","$policy":{"read":["public"],"write":["owner","sub:bob"]}}' "$B/act/$p"
  code "alice creates $p/1 (public read)"       201 "${AH[@]}" -X PUT -H 'Content-Type: application/json' -d '{"t":"a","$policy":{"read":["public"],"write":["owner"]}}' "$B/act/$p/1"
  code "alice creates $p/2 (owner-only)"        201 "${AH[@]}" -X PUT -H 'Content-Type: application/json' -d '{"t":"a","$policy":{"read":["owner"],"write":["owner"]}}' "$B/act/$p/2"
  code "bob creates $p/3, his own"              201 "${BH[@]}" -X PUT -H 'Content-Type: application/json' -d '{"t":"b","$policy":{"read":["public"],"write":["owner"]}}' "$B/act/$p/3"
  code "alice deploys $p/{id}:view"             201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=$p/{id}:view&kind=action&exec=public&$WALL"
  code "bob saves before he may read the code -> 403" 403 "${BH[@]}" -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/3:view/code"
  code "alice lets anyone read the code"         204 "${AH[@]}" -X PUT -H 'Content-Type: application/json' -d '{"read":["public"]}' "$B/act/$p/{id}:view/policy"
  code "anonymous save -> 401"                   401 -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/3:view/code"
  code "bob saves on alice's object -> 403"      403 "${BH[@]}" -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/1:view/code"
  code "bob saves on a hidden object -> 409"     409 "${BH[@]}" -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/2:view/code"
  body "... object-binding"                      '"restact_code":"object-binding"' "${BH[@]}" -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/2:view/code"
  code "bob saves on an absent object -> 409"    409 "${BH[@]}" -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/9:view/code"
  code "nothing defined or inherited -> 404"     404 "${BH[@]}" -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/3:nothing/code"
  code "bob saves over the inherited verb -> 201" 201 "${BH[@]}" -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/3:view/code"
  code "bob saves again: an edit -> 204"         204 "${BH[@]}" -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/3:view/code"
  code "alice may not write bob's definition"    403 "${AH[@]}" -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/3:view/code"
  code "bob's override runs as its caller: alice -> 403" 403 "${AH[@]}" -X POST --data-binary 'set k taken' "$B/act/$p/3:view"
  nbody "bob's object was not written for her"   '"k"' "${BH[@]}" "$B/act/$p/3"
  for spec in ro:runs_as=owner ev:event=allow; do
    v="${spec%%:*}"
    code "alice deploys $p/{id}:$v (${spec#*:})"  201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=$p/{id}:$v&kind=action&${spec#*:}&$WALL"
    code "alice lets anyone read it"             204 "${AH[@]}" -X PUT -H 'Content-Type: application/json' -d '{"read":["public"]}' "$B/act/$p/{id}:$v/policy"
    code "bob save over :$v -> 409"              409 "${BH[@]}" -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/3:$v/code"
    code "alice save over :$v -> 409"            409 "${AH[@]}" -X PUT -H "$W_CT" --data-binary @"$OP" "$B/act/$p/1:$v/code"
  done
  stop_host
}
override_block ovr
override_block ovri RESTACT_ISOLATION=process

say "Restart — policy + ownership persist (ADR-0016 + ADR-0017)"
start_host || { echo "host did not restart; see $LOG"; exit 2; }
code "after restart anonymous -> 401" 401 -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "after restart alice -> 200"     200 "${AH[@]}" -X POST --data-binary 'echo hi' "$B/act/secret:op"
stop_host

say "Trusted forwarded-identity header (ADR-0026, Phase 1): X-Forwarded-User"
start_host_trusted || { echo "host did not restart with trusted header; see $LOG"; exit 2; }
FU=(-H "X-Forwarded-User: alice")     # the perimeter proxy forwards the subject
FUB=(-H "X-Forwarded-User: bob")
code "forwarded alice (owner) -> 200"        200 "${FU[@]}"  -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "forwarded bob (not owner) -> 403"      403 "${FUB[@]}" -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "no identity header -> 401"             401 -X POST --data-binary 'echo hi' "$B/act/secret:op"
# Precedence (ADR-0026): the trusted header is consulted before the bearer path,
# so it wins even when a valid token for a different subject is also presented.
code "forwarded alice + bearer bob -> 200"   200 "${FU[@]}"  "${BH[@]}" -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "forwarded bob + bearer alice -> 403"   403 "${FUB[@]}" "${AH[@]}" -X POST --data-binary 'echo hi' "$B/act/secret:op"
# The forwarded-header principal also flows into the ambient caller identity.
F1="$(curl -gs "${FU[@]}" -X POST --data-binary 'whoami' "$B/act/who:me")"
F2="$(curl -gs "${FU[@]}" "${BH[@]}" -X POST --data-binary 'whoami' "$B/act/who:me")"
F3="$(curl -gs "${FUB[@]}" "${AH[@]}" -X POST --data-binary 'whoami' "$B/act/who:me")"
is_pw "forwarded alice sees a pairwise subject" "$F1"
[ "$F1" = "$F2" ] && ok "the forwarded subject wins over a bearer for another: the same identifier" || bad "forwarded alice + bearer bob read '$F2', not '$F1'"
[ "$F1" != "$F3" ] && ok "forwarded bob + bearer alice reads another identifier" || bad "forwarded bob + bearer alice read forwarded alice's '$F1'"
stop_host

# ---- Reserved external subjects (restact#325) -----------------------------------
# A subject from the trusted header may not carry a reserved prefix, a colon or
# interior whitespace; HS256 may mint any of those; a control character is refused
# everywhere; a bad value of either variable stops the host at boot. Run in-process
# and under process isolation.
start_host_rxs() { # start_host_rxs <extra VAR=val ...>
  env RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" \
    RESTACT_TRUSTED_IDENTITY_HEADER="X-Forwarded-User" "$@" \
    ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0; kill -0 "$HOST" 2>/dev/null || return 1; sleep 0.1; done
  return 1
}
rxs_put() { # rxs_put <path> <curl-args...> -> HTTP status
  local p="$1"; shift
  curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'Content-Type: application/json' --data-binary '{"k":"v"}' "$@" "$B/act/$p"
}
rxs_block() { # rxs_block <label> <extra VAR=val ...>
  local lbl="$1"; shift
  # a fresh data dir per block, so each block's first PUT is a create (201), not a replace (204)
  find "$DATA" -mindepth 1 -delete 2>/dev/null
  say "Reserved external subjects ($lbl): trusted header, prefix agent:"
  start_host_rxs RESTACT_RESERVED_SUBJECT_PREFIXES="agent:" "$@" || { echo "host did not start for the reserved-subject block; see $LOG"; exit 2; }
  grep -qE 'reserved.*agent:|agent:.*reserved' "$LOG" && ok "$lbl: boot line states the reserved prefix" || bad "$lbl: no boot line naming the reserved prefix"
  [ "$(rxs_put rxs/alice -H 'X-Forwarded-User: alice')" = 201 ] && ok "$lbl: ordinary header subject is served" || bad "$lbl: ordinary header subject refused"
  for v in 'agent:ws:slug' 'repo:o/r:x' 'alice smith'; do
    c="$(rxs_put rxs/refused -H "X-Forwarded-User: $v")"
    [ "$c" = 401 ] && ok "$lbl: header '$v' -> 401" || bad "$lbl: header '$v' wanted 401, got $c"
  done
  [ "$(rxs_put rxs/refused -H "Authorization: Bearer $(mint reader)")" = 201 ] && ok "$lbl: a refused header created nothing" || bad "$lbl: something is already stored at the refused path"
  c="$(rxs_put rxs/agent -H "Authorization: Bearer $(mint agent:ws:slug)")"
  [ "$c" = 201 ] && ok "$lbl: HS256 may mint the reserved namespace" || bad "$lbl: HS256 agent:ws:slug wanted 201, got $c"
  body "$lbl: provenance shows the HS256 agent subject" '"agent:ws:slug"' -H "Authorization: Bearer $(mint agent:ws:slug)" "$B/act/rxs/agent?meta=provenance"
  c="$(rxs_put rxs/spaced -H "Authorization: Bearer $(mint 'alice smith')")"
  [ "$c" = 201 ] && ok "$lbl: HS256 is exempt from the whitespace rule" || bad "$lbl: HS256 'alice smith' wanted 201, got $c"
  c="$(rxs_put rxs/ctl -H "Authorization: Bearer $(mint 'al\u0000ice')")"
  [ "$c" = 401 ] && ok "$lbl: HS256 control character -> 401" || bad "$lbl: HS256 NUL subject wanted 401, got $c"
  grep -q 'reserved-prefix' "$LOG" && ok "$lbl: refusal log names the rule class" || bad "$lbl: no refusal log line with the rule class"
  ! grep -q 'ws:slug' "$LOG" && ok "$lbl: the log never holds the subject" || bad "$lbl: the log holds part of a refused subject"
  stop_host

  say "Reserved external subjects ($lbl): RESTACT_EXTERNAL_SUBJECT_ALLOW=colon"
  start_host_rxs RESTACT_RESERVED_SUBJECT_PREFIXES="agent:" RESTACT_EXTERNAL_SUBJECT_ALLOW=colon "$@" || { echo "host did not start (allow=colon); see $LOG"; exit 2; }
  c="$(rxs_put rxs/repo -H 'X-Forwarded-User: repo:o/r:x')"
  [ "$c" = 201 ] && ok "$lbl: allow=colon admits a colon subject" || bad "$lbl: allow=colon, repo:o/r:x wanted 201, got $c"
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

# ---- Policy-filtered discovery (ADR-0139) -----------------------------------------------------
# GET /.well-known/restact and GET /openapi.json list only the verbs the caller may read or invoke
# (or owns), mark their responses for caches, and a verb's own `shape` follows the same filter. Run
# in process and under process isolation. The cells that need a script runner skip when it is
# absent unless RESTACT_REQUIRE_JS / RESTACT_REQUIRE_PY is set.
OP=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
JSR=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PYR=examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
DISC_DATA=
DISC_BASE="$RUN_DIR/auth-base.json"
disc_data_rm() { [ -n "$DISC_DATA" ] && rm -rf "$DISC_DATA"; DISC_DATA=; }
disc_cleanup() { disc_data_rm; }
trap 'cleanup; disc_cleanup' EXIT

# The operator base documents alice's private verb and a route nothing ever deploys, with the same
# operation body, so a hidden verb's documented path can be compared with an undeployed one.
cat >"$DISC_BASE" <<'JSON'
{"openapi":"3.1.0","info":{"title":"base","version":"1"},
 "paths":{
  "/act/dpriv:op":{"post":{"summary":"operator documentation","responses":{"200":{"description":"ok"}}}},
  "/act/dnever:op":{"post":{"summary":"operator documentation","responses":{"200":{"description":"ok"}}}},
  "/act/dpub:op":{"post":{"summary":"operator documentation","responses":{"200":{"description":"ok"}}}}}}
JSON

disc_wait() { # disc_wait -> 0 once the host answers /healthz, 1 if it exits first
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0; kill -0 "$HOST" 2>/dev/null || return 1; sleep 0.1; done
  return 1
}
start_host_disc() { # start_host_disc [VAR=val ...] -> an HS256 host on a fresh data dir, the base merged
  DISC_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-auth-disc.XXXXXX")"
  env RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DISC_DATA" \
    RESTACT_SEED_DIRS= RESTACT_OPENAPI_SPEC="$DISC_BASE" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!; disc_wait
}
start_host_open() { # a host with no authentication configured
  DISC_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-auth-disc.XXXXXX")"
  env RESTACT_DATA_DIR="$DISC_DATA" RESTACT_SEED_DIRS= ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!; disc_wait
}

# routes <curl-args...> -> the discovery routes, sorted, one per line (empty when the call fails)
routes() { curl -gs "$@" "$B/.well-known/restact" | jq -r '(.verbs // [])[] | .route' 2>/dev/null | sort; }
# disc_lists / disc_hides <desc> <route> <curl-args...>. disc_hides also requires that a verb list
# came back at all, so a failed call cannot pass.
disc_lists() { local d="$1" r="$2" l; shift 2; l="$(routes "$@")"
  if printf '%s\n' "$l" | grep -qxF "$r"; then ok "$d"; else bad "$d: '$r' not in [$(echo "$l")]"; fi; }
disc_hides() { local d="$1" r="$2" l; shift 2; l="$(routes "$@")"
  if [ -z "$l" ]; then bad "$d: no verb list came back"
  elif printf '%s\n' "$l" | grep -qxF "$r"; then bad "$d: '$r' leaked into [$(echo "$l")]"
  else ok "$d"; fi; }
oapi_paths() { curl -gs "$@" "$B/openapi.json" | jq -r '(.paths // {}) | keys[]' 2>/dev/null | sort; }
oapi_lists() { local d="$1" r="$2" l; shift 2; l="$(oapi_paths "$@")"
  if printf '%s\n' "$l" | grep -qxF "/act/$r"; then ok "$d"; else bad "$d: /act/$r not in the openapi paths"; fi; }
oapi_hides() { local d="$1" r="$2" l; shift 2; l="$(oapi_paths "$@")"
  if [ -z "$l" ]; then bad "$d: no openapi paths came back"
  elif printf '%s\n' "$l" | grep -qxF "/act/$r"; then bad "$d: /act/$r leaked into the openapi paths"
  else ok "$d"; fi; }
oapi_item() { local r="$1"; shift; curl -gs "$@" "$B/openapi.json" | jq -S -c --arg p "/act/$r" '.paths[$p] // null' 2>/dev/null; }
headers() { curl -gs -o /dev/null -D - "$@" | tr -d '\r' | awk '{ i=index($0,":"); if (i>0) $0=tolower(substr($0,1,i-1)) substr($0,i); print }'; }
vary_has() { local d="$1" w="$2" v; shift 2
  v="$(headers "$@" | sed -n 's/^vary: *//p' | tr 'A-Z' 'a-z' | tr -d ' ' | tr '\n' ',')"
  case ",$v" in *",$w,"*|*",$w") ok "$d";; *) bad "$d: Vary is '$v', wanted $w";; esac; }
cc_has() { local d="$1" w="$2" want="$3" c; shift 3; c="$(headers "$@" | sed -n 's/^cache-control: *//p')"
  case "$c" in *"$w"*) [ "$want" = yes ] && ok "$d" || bad "$d: Cache-Control '$c' carries $w";; *) [ "$want" = no ] && ok "$d" || bad "$d: Cache-Control '$c' lacks $w";; esac; }
etag_of2() { headers "$@" | sed -n 's/^etag: *//p'; }
verbs_of() { # verbs_of <kind> <curl-args...> -> the `verbs=` names an obj-probe/JS/Python shape probe returned
  local k="$1"; shift
  case "$k" in
    wasm) curl -gs "$@" | sed -n 's/.*verbs=\[\([^]]*\)\].*/\1/p' | tr ',' '\n';;
    js)   curl -gs "$@" | jq -r '.[]?' 2>/dev/null;;
    py)   curl -gs "$@" | tr ',' '\n';;
  esac
}
shape_cell() { # shape_cell <desc> <kind> <want in|out> <verb> <curl-args...>
  local d="$1" k="$2" w="$3" v="$4" l; shift 4; l="$(verbs_of "$k" "$@")"
  if [ -z "$l" ]; then bad "$d: no shape came back"; return; fi
  if printf '%s\n' "$l" | grep -qxF "$v"; then
    [ "$w" = in ] && ok "$d" || bad "$d: '$v' leaked into the shape [$(echo "$l")]"
  else
    [ "$w" = out ] && ok "$d" || bad "$d: '$v' missing from the shape [$(echo "$l")]"
  fi
}

disc_block() { # disc_block <label> [VAR=val ...]
  local lbl="$1"; shift
  say "Policy-filtered discovery ($lbl, ADR-0139)"
  start_host_disc RESTACT_TRUSTED_IDENTITY_HEADER=X-Forwarded-User RESTACT_CORS_ALLOW_ORIGIN=https://app.example "$@" \
    || { echo "host did not start for the discovery block; see $LOG"; exit 2; }
  local DAVE ERIN CAROL EXPIRED BADSIG
  DAVE="$(mint dave)"; ERIN="$(mint erin)"; CAROL="$(mint carol)"
  local DH=(-H "Authorization: Bearer $DAVE") EH=(-H "Authorization: Bearer $ERIN") CH=(-H "Authorization: Bearer $CAROL")
  local exp h p sig
  exp=$(( $(date +%s) - 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url); p=$(printf '%s' "{\"sub\":\"alice\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url); EXPIRED="$h.$p.$sig"
  BADSIG="${ALICE%?}x"
  local BADH=(-H "Authorization: Bearer $BADSIG") EXH=(-H "Authorization: Bearer $EXPIRED")

  # Fixtures, all alice's. A verb is born owner-only; each policy below admits one more principal.
  code "[$lbl] deploy dpub:op (execute public)"  201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=dpub:op&kind=action&exec=public&$WALL"
  code "[$lbl] deploy dpriv:op (born private)"   201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=dpriv:op&kind=action&$WALL"
  code "[$lbl] deploy dexec:op"                  201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=dexec:op&kind=action&$WALL"
  code "[$lbl] dexec:op executable by dave only" 204 "${AH[@]}" -X PUT -H 'Content-Type: application/json' --data-binary '{"execute":"sub:dave"}' "$B/act/dexec:op/policy"
  code "[$lbl] deploy dread:op"                  201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=dread:op&kind=action&$WALL"
  code "[$lbl] dread:op readable by erin only"   204 "${AH[@]}" -X PUT -H 'Content-Type: application/json' --data-binary '{"read":"sub:erin"}' "$B/act/dread:op/policy"
  code "[$lbl] object dr/1 readable by carol"    201 "${AH[@]}" -X PUT -H 'Content-Type: application/json' --data-binary '{"k":"v","$policy":{"read":["sub:carol"]}}' "$B/act/dr/1"
  code "[$lbl] deploy dcar:op"                   201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=dcar:op&kind=action&$WALL"
  code "[$lbl] dcar:op executable by readers of dr/1" 204 "${AH[@]}" -X PUT -H 'Content-Type: application/json' --data-binary '{"execute":"readers:dr/1"}' "$B/act/dcar:op/policy"

  say "[$lbl] Discovery lists the verbs the caller may read or invoke (check 1)"
  disc_lists "[$lbl] anonymous sees the public verb"      dpub:op
  disc_hides "[$lbl] anonymous does not see dpriv:op"     dpriv:op
  disc_hides "[$lbl] anonymous does not see dexec:op"     dexec:op
  disc_hides "[$lbl] anonymous does not see dread:op"     dread:op
  disc_lists "[$lbl] bob sees the public verb"            dpub:op "${BH[@]}"
  disc_hides "[$lbl] bob does not see dpriv:op"           dpriv:op "${BH[@]}"
  disc_hides "[$lbl] bob does not see dexec:op"           dexec:op "${BH[@]}"
  for r in dpub:op dpriv:op dexec:op dread:op dcar:op; do disc_lists "[$lbl] alice (owner) sees $r" "$r" "${AH[@]}"; done
  disc_lists "[$lbl] dave (execute only) sees dexec:op"   dexec:op "${DH[@]}"
  disc_hides "[$lbl] dave does not see dread:op"          dread:op "${DH[@]}"
  disc_lists "[$lbl] erin (read only) sees dread:op"      dread:op "${EH[@]}"
  disc_hides "[$lbl] erin does not see dexec:op"          dexec:op "${EH[@]}"
  disc_lists "[$lbl] carol (readers:dr/1) sees dcar:op"   dcar:op "${CH[@]}"
  disc_hides "[$lbl] bob does not see dcar:op"            dcar:op "${BH[@]}"
  code "[$lbl] alice revokes carol's read of dr/1" 204 "${AH[@]}" -X PUT -H 'Content-Type: application/json' --data-binary '{"k":"v","$policy":{"read":["owner"]}}' "$B/act/dr/1"
  disc_hides "[$lbl] carol no longer sees dcar:op at the next request" dcar:op "${CH[@]}"
  disc_lists "[$lbl] alice still sees dcar:op"            dcar:op "${AH[@]}"
  # A forwarded identity is a principal like any other (the trusted-header leg).
  disc_lists "[$lbl] forwarded alice sees dpriv:op"       dpriv:op -H "X-Forwarded-User: alice"
  disc_hides "[$lbl] forwarded bob does not see dpriv:op" dpriv:op -H "X-Forwarded-User: bob"

  local SA SB SANON
  SANON="$(curl -gs "$B/.well-known/restact" | jq -S -c '.service')"; SA="$(curl -gs "${AH[@]}" "$B/.well-known/restact" | jq -S -c '.service')"; SB="$(curl -gs "${BH[@]}" "$B/.well-known/restact" | jq -S -c '.service')"
  if [ -n "$SANON" ] && [ "$SANON" != null ] && [ "$SANON" = "$SA" ] && [ "$SA" = "$SB" ]; then ok "[$lbl] the service object is identical for anonymous, alice and bob"; else bad "[$lbl] the service object differs between callers"; fi

  say "[$lbl] The discovery ownership marker (verb-owned-by-caller)"
  code "[$lbl] deploy own/{id}:render (alice, execute public)" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=own/{id}:render&kind=action&exec=public&$WALL"
  code "[$lbl] bob creates own/b1"                            201 "${BH[@]}" -X PUT -H 'Content-Type: application/json' --data-binary '{"k":"v"}' "$B/act/own/b1"
  code "[$lbl] deploy own/b1:render (bob's shadow, execute public)" 201 "${BH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=own/b1:render&kind=action&exec=public&$WALL"
  local who
  for who in alice bob anonymous; do
    local WH=(); case "$who" in alice) WH=("${AH[@]}");; bob) WH=("${BH[@]}");; esac
    if [ "$(curl -gs "${WH[@]}" "$B/.well-known/restact" | jq -r '.service.features | index("verb-owned-by-caller") != null')" = true ]; then ok "[$lbl] $who: the token is advertised"; else bad "[$lbl] $who: verb-owned-by-caller not advertised"; fi
    if [ "$(curl -gs "${WH[@]}" "$B/.well-known/restact" | jq -r '[.verbs[] | select(.ownedByCaller | type != "boolean")] | length')" = 0 ] \
       && [ "$(curl -gs "${WH[@]}" "$B/.well-known/restact" | jq -r '.verbs | length > 0')" = true ]; then ok "[$lbl] $who: every entry carries a boolean ownedByCaller"; else bad "[$lbl] $who: an entry lacks a boolean ownedByCaller"; fi
  done
  owned_of() { local r="$1"; shift; curl -gs "$@" "$B/.well-known/restact" | jq -r --arg r "$r" '[.verbs[] | select(.route == $r)] | if length == 1 then (.[0].ownedByCaller | tostring) else "entries:\(length)" end'; }
  owned_is() { local d="$1" want="$2" r="$3" got; shift 3; got="$(owned_of "$r" "$@")"; if [ "$got" = "$want" ]; then ok "$d"; else bad "$d: ownedByCaller for $r is '$got', wanted $want"; fi; }
  owned_is "[$lbl] alice owns her template"                 true  'own/{id}:render' "${AH[@]}"
  owned_is "[$lbl] alice does not own bob's shadow"         false 'own/b1:render'   "${AH[@]}"
  owned_is "[$lbl] bob does not own alice's template"       false 'own/{id}:render' "${BH[@]}"
  owned_is "[$lbl] bob owns his shadow"                     true  'own/b1:render'   "${BH[@]}"
  owned_is "[$lbl] anonymous owns neither (template)"       false 'own/{id}:render'
  owned_is "[$lbl] anonymous owns neither (shadow)"         false 'own/b1:render'
  owned_is "[$lbl] bob: alice's public verb dpub:op is not his"   false dpub:op "${BH[@]}"
  owned_is "[$lbl] dave (execute only) does not own dexec:op"      false dexec:op "${DH[@]}"
  owned_is "[$lbl] erin (read only) does not own dread:op"         false dread:op "${EH[@]}"
  owned_is "[$lbl] forwarded alice owns dpriv:op"           true  dpriv:op -H "X-Forwarded-User: alice"
  owned_is "[$lbl] forwarded bob lists dpub:op as not his"  false dpub:op -H "X-Forwarded-User: bob"
  # The marker is the entry's: meta and openapi never carry it.
  case "$(curl -gs "${AH[@]}" "$B/act/dpub:op/meta")" in *ownedByCaller*) bad "[$lbl] :verb/meta carries ownedByCaller";; *) ok "[$lbl] :verb/meta does not carry ownedByCaller";; esac
  case "$(curl -gs "${AH[@]}" "$B/openapi.json")" in *ownedByCaller*) bad "[$lbl] /openapi.json carries ownedByCaller";; *) ok "[$lbl] /openapi.json does not carry ownedByCaller";; esac
  # A delegated or forged marker cannot be injected through a request: the member is server-computed.
  owned_is "[$lbl] a request header cannot set the marker" false dpub:op -H "X-Owned-By-Caller: true" "${BH[@]}"

  # The marker needs the owner's own code in place: a write grantee's replacement turns it false, and only
  # the owner's own deployment turns it back (implicit binding lets the grantee act on this unbound route).
  code "[$lbl] deploy ownw:op (alice)"                  201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=ownw:op&kind=action&exec=public&$WALL"
  code "[$lbl] alice opens write to sub:bob"            204 "${AH[@]}" -X PUT -H 'Content-Type: application/json' --data-binary '{"write":["owner","sub:bob"]}' "$B/act/ownw:op/policy"
  owned_is "[$lbl] alice owns ownw:op before bob writes" true ownw:op "${AH[@]}"
  code "[$lbl] bob PUT code on ownw:op (write grantee)" 204 "${BH[@]}" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$IDENT" "$B/act/ownw:op/code"
  owned_is "[$lbl] alice reads false after bob replaced the code" false ownw:op "${AH[@]}"
  owned_is "[$lbl] bob does not own it either"            false ownw:op "${BH[@]}"
  code "[$lbl] alice redeploys ownw:op"                 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=ownw:op&kind=action&$WALL"
  owned_is "[$lbl] alice reads true after her own redeploy" true ownw:op "${AH[@]}"

  say "[$lbl] A credential that fails is refused, never read as anonymous (check 1)"
  code "[$lbl] discovery, bad signature -> 401"  401 "${BADH[@]}" "$B/.well-known/restact"
  code "[$lbl] discovery, expired token -> 401"  401 "${EXH[@]}"  "$B/.well-known/restact"
  code "[$lbl] openapi, bad signature -> 401"    401 "${BADH[@]}" "$B/openapi.json"
  code "[$lbl] openapi, expired token -> 401"    401 "${EXH[@]}"  "$B/openapi.json"

  say "[$lbl] A path-scoped sub-token reaches no verb route (check 1)"
  local ST SUB
  ST="$(curl -gs "${AH[@]}" -X POST -H 'Content-Type: application/json' --data-binary '{"prefix":"dr/1"}' "$B/act/tokens/sub" | jq -r '.token')"
  SUB=(-H "Authorization: Bearer $ST")
  if [ "$(curl -gs "${SUB[@]}" "$B/.well-known/restact" | jq -c '.verbs')" = '[]' ]; then ok "[$lbl] a sub-token's discovery has verbs: []"; else bad "[$lbl] a sub-token's discovery lists verbs"; fi
  if [ "$(curl -gs "${SUB[@]}" "$B/.well-known/restact" | jq -S -c '.service')" = "$SANON" ]; then ok "[$lbl] and the full service object"; else bad "[$lbl] a sub-token's service object differs"; fi

  say "[$lbl] /openapi.json follows the same filter and the ETag is per caller (check 2)"
  oapi_lists "[$lbl] openapi: alice sees dexec:op"        dexec:op "${AH[@]}"
  oapi_hides "[$lbl] openapi: anonymous does not see dexec:op" dexec:op
  oapi_hides "[$lbl] openapi: bob does not see dexec:op"  dexec:op "${BH[@]}"
  oapi_lists "[$lbl] openapi: dave sees dexec:op"         dexec:op "${DH[@]}"
  oapi_hides "[$lbl] openapi: dave does not see dread:op" dread:op "${DH[@]}"
  oapi_lists "[$lbl] openapi: erin sees dread:op"         dread:op "${EH[@]}"
  oapi_lists "[$lbl] openapi: anonymous sees the public verb" dpub:op
  local TA TN
  TA="$(etag_of2 "${AH[@]}" "$B/openapi.json")"; TN="$(etag_of2 "$B/openapi.json")"
  if [ -n "$TA" ] && [ -n "$TN" ] && [ "$TA" != "$TN" ]; then ok "[$lbl] alice's and anonymous's ETags differ"; else bad "[$lbl] ETags: alice '$TA' anonymous '$TN'"; fi
  code "[$lbl] alice's ETag sent anonymously does not 304"  200 -H "If-None-Match: $TA" "$B/openapi.json"
  code "[$lbl] alice's own ETag -> 304"                     304 "${AH[@]}" -H "If-None-Match: $TA" "$B/openapi.json"
  code "[$lbl] anonymous's own ETag -> 304"                 304 -H "If-None-Match: $TN" "$B/openapi.json"

  say "[$lbl] The operator base merges a hidden verb as one that is not deployed (check 4)"
  local IA IB IN IP
  IN="$(oapi_item dnever:op)"; IB="$(oapi_item dpriv:op "${BH[@]}")"; IA="$(oapi_item dpriv:op "${AH[@]}")"; IP="$(oapi_item dpub:op "${BH[@]}")"
  if [ -n "$IN" ] && [ "$IN" != null ] && [ "$(oapi_item dpriv:op)" = "$IN" ]; then ok "[$lbl] anonymous: the hidden verb's documented path equals an undeployed one"; else bad "[$lbl] anonymous path item for dpriv:op '$(oapi_item dpriv:op)' differs from the undeployed '$IN'"; fi
  if [ "$IB" = "$IN" ]; then ok "[$lbl] bob: the hidden verb's documented path equals an undeployed one"; else bad "[$lbl] bob path item for dpriv:op '$IB' differs from the undeployed '$IN'"; fi
  case "$IA" in *x-restact-verb*) ok "[$lbl] alice: the owner's path item carries the live x-restact-verb";; *) bad "[$lbl] alice's path item for dpriv:op lacks x-restact-verb: $IA";; esac
  case "$IP" in *x-restact-verb*) ok "[$lbl] bob: a visible documented verb carries the live x-restact-verb";; *) bad "[$lbl] bob's path item for dpub:op lacks x-restact-verb: $IP";; esac

  say "[$lbl] Cache headers (check 3)"
  for ep in .well-known/restact openapi.json; do
    vary_has "[$lbl] $ep anonymous 200: Vary names Authorization"   authorization "$B/$ep"
    vary_has "[$lbl] $ep alice 200: Vary names Authorization"       authorization "${AH[@]}" "$B/$ep"
    vary_has "[$lbl] $ep bad token 401: Vary names Authorization"   authorization "${BADH[@]}" "$B/$ep"
    vary_has "[$lbl] $ep names the trusted identity header"         x-forwarded-user "$B/$ep"
    vary_has "[$lbl] $ep keeps the CORS Vary: Origin"               origin -H "Origin: https://app.example" "$B/$ep"
    vary_has "[$lbl] $ep with Origin still names Authorization"     authorization -H "Origin: https://app.example" "$B/$ep"
    cc_has   "[$lbl] $ep alice's response is private"               private yes "${AH[@]}" "$B/$ep"
    cc_has   "[$lbl] $ep anonymous's response is not private"       private no "$B/$ep"
  done
  vary_has "[$lbl] openapi alice 304: Vary names Authorization" authorization "${AH[@]}" -H "If-None-Match: $TA" "$B/openapi.json"
  vary_has "[$lbl] openapi anonymous 304: Vary names Authorization" authorization -H "If-None-Match: $TN" "$B/openapi.json"
  cc_has   "[$lbl] openapi alice's 304 is private" private yes "${AH[@]}" -H "If-None-Match: $TA" "$B/openapi.json"

  say "[$lbl] A verb's shape lists the verbs its frame principal may see (check 7)"
  local SHP="$B/act/shp/1"
  # public read: bob's frame calls shape() on it
  code "[$lbl] alice creates shp/1"       201 "${AH[@]}" -X PUT -H 'Content-Type: application/json' --data-binary '{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$SHP"
  code "[$lbl] deploy shp/{id}:probe (Wasm, execute public)" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=shp/{id}:probe&kind=action&exec=public&$WALL"
  code "[$lbl] deploy shp/{id}:oprobe (Wasm, runs as owner)" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=shp/{id}:oprobe&kind=action&exec=public&runs_as=owner&$WALL"
  code "[$lbl] deploy shp/{id}:pubv (execute public)"        201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=shp/{id}:pubv&kind=action&exec=public&$WALL"
  code "[$lbl] deploy shp/{id}:secv (born private)"          201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=shp/{id}:secv&kind=action&$WALL"
  shape_cell "[$lbl] wasm: bob's shape lists the public verb"     wasm in  pubv "${BH[@]}" -X POST --data-binary shape "$SHP:probe"
  shape_cell "[$lbl] wasm: bob's shape omits alice's private verb" wasm out secv "${BH[@]}" -X POST --data-binary shape "$SHP:probe"
  shape_cell "[$lbl] wasm: alice's shape lists her private verb"   wasm in  secv "${AH[@]}" -X POST --data-binary shape "$SHP:probe"
  shape_cell "[$lbl] wasm: runs-as-owner frame run by bob lists the owner's view" wasm in secv "${BH[@]}" -X POST --data-binary shape "$SHP:oprobe"
  shape_cell "[$lbl] wasm: shape-at omits the verb for bob too"    wasm out secv "${BH[@]}" -X POST --data-binary "shapeat shp/1" "$SHP:probe"

  if [ -f "$JSR" ]; then
    code "[$lbl] deploy shp/{id}:jsprobe (JS)" 201 "${AH[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return JSON.stringify(obj.shape().verbs); }' "$B/act/modules?verb=shp/{id}:jsprobe&kind=action&exec=public&lang=text/javascript&$WALL"
    shape_cell "[$lbl] js: bob's shape lists the public verb"      js in  pubv "${BH[@]}" -X POST --data-binary x "$SHP:jsprobe"
    shape_cell "[$lbl] js: bob's shape omits alice's private verb" js out secv "${BH[@]}" -X POST --data-binary x "$SHP:jsprobe"
    shape_cell "[$lbl] js: alice's shape lists her private verb"   js in  secv "${AH[@]}" -X POST --data-binary x "$SHP:jsprobe"
  elif [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then bad "[$lbl] JS runner missing ($JSR) but RESTACT_REQUIRE_JS=1: build it with scripts/build-js-runner.sh"
  else say "[$lbl] skip: JS runner not built ($JSR)"; fi
  if [ -f "$PYR" ]; then
    code "[$lbl] deploy shp/{id}:pyprobe (Python)" 201 "${AH[@]}" -X POST -H 'Content-Type: text/x-python' --data-binary 'def invoke(i): return ",".join(obj.shape().verbs)' "$B/act/modules?verb=shp/{id}:pyprobe&kind=action&exec=public&lang=text/x-python&$WALL"
    shape_cell "[$lbl] py: bob's shape lists the public verb"      py in  pubv "${BH[@]}" -X POST --data-binary x "$SHP:pyprobe"
    shape_cell "[$lbl] py: bob's shape omits alice's private verb" py out secv "${BH[@]}" -X POST --data-binary x "$SHP:pyprobe"
    shape_cell "[$lbl] py: alice's shape lists her private verb"   py in  secv "${AH[@]}" -X POST --data-binary x "$SHP:pyprobe"
  elif [ "${RESTACT_REQUIRE_PY:-0}" = 1 ]; then bad "[$lbl] Python runner missing ($PYR) but RESTACT_REQUIRE_PY=1: build it with scripts/build-py-runner.sh"
  else say "[$lbl] skip: Python runner not built ($PYR)"; fi
  stop_host; disc_data_rm
}
disc_block "in-process"
disc_block "process isolation" RESTACT_ISOLATION=process

say "Policy-filtered discovery on an anonymous-open host lists every verb (check 1)"
start_host_open || { echo "open host did not start; see $LOG"; exit 2; }
code "open: deploy dpub:op (execute public)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=dpub:op&kind=action&exec=public&$WALL"
code "open: deploy dpriv:op (born private)"  201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=dpriv:op&kind=action&$WALL"
disc_lists "open: anonymous sees the public verb"  dpub:op
disc_lists "open: anonymous sees the born-private verb it owns" dpriv:op
if [ "$(curl -gs "$B/.well-known/restact" | jq -r '[.verbs[] | .ownedByCaller] | (length > 0) and all(. == false)')" = true ]; then ok "open: the anonymous principal reads ownedByCaller false even on the verbs it deployed"; else bad "open: ownedByCaller is not false on every entry for the anonymous principal"; fi
oapi_lists "open: openapi lists the born-private verb" dpriv:op
stop_host; disc_data_rm

# ---- anonymous callers and async operations (#980) ------------------------
# With auth configured every anonymous caller shares one owner namespace, so an anonymous
# async operation would be listable/pollable/cancellable by all of them. Rules: anonymous
# `Prefer: respond-async` is ignored (sync 200, no Location, no operation); anonymous
# GET /operations is empty; anonymous GET /operations/{id} is 404; anonymous DELETE is 401
# before the id is looked up. An authenticated caller's flow and an auth-less host are unchanged.
start_host_env() { # start_host_env <VAR=val ...> -- HS256 host, implicit binding
  env RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" "$@" \
    ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && return 0; kill -0 "$HOST" 2>/dev/null || return 1; sleep 0.1; done
  return 1
}
anonops_block() { # anonops_block <label> <extra VAR=val ...>
  local lbl="$1"; shift
  say "Anonymous callers and async operations, auth configured ($lbl)"
  start_host_env "$@" || { echo "host did not start for the anonymous-operations block; see $LOG"; exit 2; }
  code "[$lbl] alice deploys anonops:run (public)" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=anonops:run&kind=action&exec=public&$WALL"
  # Rule 1: anonymous respond-async runs synchronously. Capture status, Location and body.
  local hdr; hdr="$(curl -gs -D - -o /dev/null -X POST -H 'Prefer: respond-async' --data-binary 'echo hi' "$B/act/anonops:run" | tr -d '\r')"
  case "$(printf '%s' "$hdr" | head -1)" in *" 200"*) ok "[$lbl] anonymous respond-async runs sync (200)";; *) bad "[$lbl] anonymous respond-async wanted 200, got: $(printf '%s' "$hdr" | head -1)";; esac
  printf '%s' "$hdr" | grep -qi '^location:' && bad "[$lbl] anonymous respond-async returned a Location" || ok "[$lbl] anonymous respond-async has no Location"
  body "[$lbl] anonymous respond-async body is the sync result" 'hi' -X POST -H 'Prefer: respond-async' --data-binary 'echo hi' "$B/act/anonops:run"
  # Rule 2: nothing anonymous exists to list.
  local l; l="$(curl -gs "$B/operations" | tr -d ' \n')"
  [ "$l" = '{"operations":[]}' ] && ok "[$lbl] anonymous GET /operations is empty" || bad "[$lbl] anonymous GET /operations wanted empty, got '$l'"
  # alice's real operation is the realistic leak target.
  local opid; opid="$(curl -gs -X POST "${AH[@]}" -H 'Prefer: respond-async' --data-binary 'echo hi' "$B/act/anonops:run" | python3 -c "import sys,json;print(json.load(sys.stdin).get('name','').rpartition('/')[2])" 2>/dev/null)"
  [ -n "$opid" ] && ok "[$lbl] alice's respond-async still yields an operation ($opid)" || bad "[$lbl] alice's respond-async yielded no operation id"
  code "[$lbl] alice polls her op" 200 "${AH[@]}" "$B/operations/$opid"
  body "[$lbl] alice lists her op" "$opid" "${AH[@]}" "$B/operations"
  l="$(curl -gs "$B/operations" | tr -d ' \n')"
  [ "$l" = '{"operations":[]}' ] && ok "[$lbl] anonymous list stays empty beside alice's op" || bad "[$lbl] anonymous list leaked: '$l'"
  # Rule 3: anonymous GET is 404 (real and made-up id).
  code "[$lbl] anonymous GET of alice's op id -> 404" 404 "$B/operations/$opid"
  code "[$lbl] anonymous GET of a made-up id -> 404" 404 "$B/operations/op-9999-nope"
  # Rule 4: anonymous DELETE is 401 for a real and a made-up id alike, and cancels nothing.
  code "[$lbl] anonymous DELETE of alice's op id -> 401" 401 -X DELETE "$B/operations/$opid"
  code "[$lbl] anonymous DELETE of a made-up id -> 401" 401 -X DELETE "$B/operations/op-9999-nope"
  code "[$lbl] alice's op survives the anonymous DELETE" 200 "${AH[@]}" "$B/operations/$opid"
  code "[$lbl] bob cannot cancel alice's op (owner scope)" 404 "${BH[@]}" -X DELETE "$B/operations/$opid"
  code "[$lbl] alice cancels her own op" 200 "${AH[@]}" -X DELETE "$B/operations/$opid"
  stop_host
  rm -rf "${DATA:?}"/* 2>/dev/null

  say "Anonymous respond-async on a host with NO auth stays accepted ($lbl)"
  local OPEN; OPEN="$(mktemp -d "${TMPDIR:-/tmp}/restact-auth-anonops.XXXXXX")"
  env RESTACT_DATA_DIR="$OPEN" RESTACT_SEED_DIRS= "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  local up=0
  for _ in $(seq 1 3000); do curl -sf localhost:$RESTACT_TEST_PORT/healthz >/dev/null 2>&1 && { up=1; break; }; kill -0 "$HOST" 2>/dev/null || break; sleep 0.1; done
  [ "$up" = 1 ] || { echo "open host did not start for the anonymous-operations block; see $LOG"; exit 2; }
  code "[$lbl] open: deploy anonops:run" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=anonops:run&kind=action&exec=public&$WALL"
  code "[$lbl] open: anonymous respond-async -> 202" 202 -X POST -H 'Prefer: respond-async' --data-binary 'echo hi' "$B/act/anonops:run"
  stop_host; rm -rf "$OPEN"
}
anonops_block "in-process"
anonops_block "process isolation" RESTACT_ISOLATION=process

# An HS256 token must carry `exp`, and its remaining lifetime is capped by
# RESTACT_JWT_MAX_TTL_SECS (default 7 days, `off` lifts the cap but never the `exp` requirement).
mint_exp() { # mint_exp <sub> <exp-claim-json-or-empty> -> HS256 JWT; an empty <exp> omits the claim
  local sub="$1" exp="$2" h p sig
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\"${exp:+,\"exp\":$exp}}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}
exp_block() { # exp_block <label> <extra VAR=val ...>
  local lbl="$1"; shift
  local now week good over none
  now=$(date +%s); week=604800  # wallclock-ok: a token exp is built from the wall clock
  good="$(mint_exp expalice $((now + week)))"
  over="$(mint_exp expalice $((now + week + 3600)))"
  none="$(mint_exp expalice '')"
  unset RESTACT_JWT_MAX_TTL_SECS  # the first host must see the default, whatever the caller exported
  say "HS256 exp is required and the lifetime is capped ($lbl)"
  start_host_env "$@" || { echo "host did not start for the exp block; see $LOG"; exit 2; }
  code "[$lbl] a token with exp = now + 7d writes" 201 -X PUT -H "Authorization: Bearer $good" -H 'Content-Type: application/json' -d '{"v":1}' "$B/act/expblock/doc"
  code "[$lbl] a token with exp = now + 7d reads" 200 -H "Authorization: Bearer $good" "$B/act/expblock/doc"
  code "[$lbl] a token with no exp is refused" 401 -H "Authorization: Bearer $none" "$B/act/expblock/doc"
  body "[$lbl] the exp-less refusal names the reason" "missing exp" -H "Authorization: Bearer $none" "$B/act/expblock/doc"
  code "[$lbl] a token over the 7d default cap is refused" 401 -H "Authorization: Bearer $over" "$B/act/expblock/doc"
  body "[$lbl] the over-cap refusal names the reason" "lifetime" -H "Authorization: Bearer $over" "$B/act/expblock/doc"
  code "[$lbl] an exp-less token cannot mint a sub-token" 401 -X POST -H "Authorization: Bearer $none" -H 'Content-Type: application/json' -d '{"prefix":"expblock"}' "$B/act/tokens/sub"
  code "[$lbl] an over-cap token cannot mint a sub-token" 401 -X POST -H "Authorization: Bearer $over" -H 'Content-Type: application/json' -d '{"prefix":"expblock"}' "$B/act/tokens/sub"
  body "[$lbl] a within-cap token mints a sub-token (control)" "token" -X POST -H "Authorization: Bearer $good" -H 'Content-Type: application/json' -d '{"prefix":"expblock"}' "$B/act/tokens/sub"
  stop_host
  rm -rf "${DATA:?}"/* 2>/dev/null

  say "RESTACT_JWT_MAX_TTL_SECS=off lifts the cap, not the exp requirement ($lbl)"
  start_host_env RESTACT_JWT_MAX_TTL_SECS=off "$@" || { echo "host did not start for the exp block with the cap off; see $LOG"; exit 2; }
  code "[$lbl] cap off: an over-cap token writes" 201 -X PUT -H "Authorization: Bearer $over" -H 'Content-Type: application/json' -d '{"v":1}' "$B/act/expblock/doc"
  code "[$lbl] cap off: a far-future exp reads" 200 -H "Authorization: Bearer $(mint_exp expalice 9999999999)" "$B/act/expblock/doc"
  code "[$lbl] cap off: a token with no exp is still refused" 401 -H "Authorization: Bearer $none" "$B/act/expblock/doc"
  stop_host
  rm -rf "${DATA:?}"/* 2>/dev/null
}
exp_block "in-process"
exp_block "process isolation" RESTACT_ISOLATION=process

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
