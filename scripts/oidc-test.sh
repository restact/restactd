#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Generic OIDC / JWKS verification test (ADR-0026 Phase 2).
#
# Exercises the *live* JWKS-fetch path that the in-process unit tests mock: a
# local Node process generates an RSA keypair, serves the public JWKS over HTTP,
# and mints RS256 tokens; the host is started with RESTACT_OIDC_* pointing at
# that JWKS URL and we check that a valid forwarded token establishes the
# principal (subject/roles/scopes flow through to the ambient identity + MOO
# ownership), while expired / wrong-audience / bad-signature / unknown-kid tokens
# all fail closed (401). No HS256 secret is set, so a present-but-invalid token
# can never silently become anonymous.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v node >/dev/null 2>&1 || { echo "this test needs node to serve JWKS + mint RS256 tokens"; exit 2; }

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
IDENT=examples/identity-probe/target/wasm32-wasip1/release/identity_probe.wasm
DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-oidc.XXXXXX")"
run_dir_init oidc
LOG="$RUN_DIR/host.log"
NODELOG="$RUN_DIR/jwks.log"
TOK_FILE="$(mktemp "${TMPDIR:-/tmp}/restact-oidc-tok.XXXXXX")"
SERVE_JS="$(mktemp "${TMPDIR:-/tmp}/restact-oidc-serve.XXXXXX.js")"
JWKS_PORT=   # chosen by the OS (node listens on :0) and reported back via $TOK_FILE
OIDC_ISS="https://issuer.oidc.test/"
OIDC_AUD="restact-oidc-test"
HS_SECRET="test-secret-$$-padding-to-32-bytes"
PASS=0; FAIL=0; HOST=; NODE=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() {
  local rc=$?
  [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }
  [ -n "$NODE" ] && { kill "$NODE" 2>/dev/null; wait "$NODE" 2>/dev/null; }
  rm -rf "$DATA" "$TOK_FILE" "$SERVE_JS"
  run_dir_finish "$rc"
}
trap cleanup EXIT

# A Node helper: generate the signing key, mint the token matrix to $TOK_FILE,
# and serve the public JWKS at /jwks until killed.
cat >"$SERVE_JS" <<'NODE_EOF'
const http = require('http');
const crypto = require('crypto');
const fs = require('fs');
const b64 = (b) => Buffer.from(b).toString('base64url');
const ISS = process.env.OIDC_ISS, AUD = process.env.OIDC_AUD, TOK = process.env.TOK_FILE;

const rsa = crypto.generateKeyPairSync('rsa', { modulusLength: 2048 });
const attacker = crypto.generateKeyPairSync('rsa', { modulusLength: 2048 });
const jwk = rsa.publicKey.export({ format: 'jwk' });
jwk.kid = 'oidc-rsa-1'; jwk.alg = 'RS256'; jwk.use = 'sig';
const jwks = JSON.stringify({ keys: [jwk] });

function sign(claims, kid, key) {
  const h = b64(JSON.stringify({ alg: 'RS256', typ: 'JWT', kid }));
  const p = b64(JSON.stringify(claims));
  const sig = crypto.sign('RSA-SHA256', Buffer.from(`${h}.${p}`), key);
  return `${h}.${p}.${b64(sig)}`;
}
function hs256(claims) {
  const h = b64(JSON.stringify({ alg: 'HS256', typ: 'JWT' }));
  const p = b64(JSON.stringify(claims));
  return `${h}.${p}.${b64(crypto.createHmac('sha256', process.env.HS_SECRET).update(`${h}.${p}`).digest())}`;
}
const now = Math.floor(Date.now() / 1000);
const base = (sub) => ({ sub, iss: ISS, aud: AUD, iat: now - 10, nbf: now - 10,
                         scope: 'read write', roles: ['editor', 'admin'], dept: 'eng' });
const tokens = {
  VALID:      sign({ ...base('alice@corp.example'), exp: now + 3600 }, 'oidc-rsa-1', rsa.privateKey),
  VALID_BOB:  sign({ ...base('bob@corp.example'),   exp: now + 3600 }, 'oidc-rsa-1', rsa.privateKey),
  EXPIRED:    sign({ ...base('alice@corp.example'), exp: now - 10 },   'oidc-rsa-1', rsa.privateKey),
  WRONGAUD:   sign({ ...base('alice@corp.example'), aud: 'someone-else', exp: now + 3600 }, 'oidc-rsa-1', rsa.privateKey),
  BADSIG:     sign({ ...base('alice@corp.example'), exp: now + 3600 }, 'oidc-rsa-1', attacker.privateKey),
  // restact#325: subjects the reserved-subject rules refuse from an external source.
  AGENT:      sign({ ...base('agent:ws:slug'), exp: now + 3600 }, 'oidc-rsa-1', rsa.privateKey),
  COLON:      sign({ ...base('repo:o/r:ref:refs/heads/main'), exp: now + 3600 }, 'oidc-rsa-1', rsa.privateKey),
  SPACE:      sign({ ...base('alice smith'), exp: now + 3600 }, 'oidc-rsa-1', rsa.privateKey),
  ZWSP:       sign({ ...base('al\u200Bice'), exp: now + 3600 }, 'oidc-rsa-1', rsa.privateKey),
  // An HS256 bearer minted with the host secret for the reserved namespace (restact#325: exempt).
  HS_AGENT:   hs256({ sub: 'agent:ws:slug', exp: now + 3600 }),
  // Roles nested as Keycloak sends them, and the same role only in the default claim.
  NESTED:     sign({ ...base('carol@corp.example'), roles: undefined, realm_access: { roles: ['kc-admin'] }, exp: now + 3600 }, 'oidc-rsa-1', rsa.privateKey),
  TOPONLY:    sign({ ...base('dave@corp.example'), roles: ['kc-admin'], exp: now + 3600 }, 'oidc-rsa-1', rsa.privateKey),
  HS_ROLE:    hs256({ sub: 'erin', roles: ['kc-admin'], exp: now + 3600 }),
  HS_NESTED:  hs256({ sub: 'frank', realm_access: { roles: ['kc-admin'] }, exp: now + 3600 }),
  UNKNOWNKID: sign({ ...base('alice@corp.example'), exp: now + 3600 }, 'no-such-kid', rsa.privateKey),
};
const server = http.createServer((req, res) => {
  if (req.url === '/jwks') { res.writeHead(200, { 'content-type': 'application/json' }); res.end(jwks); }
  else { res.writeHead(404); res.end('no'); }
});
// Listen on an OS-chosen free port, then publish the port + token matrix
// atomically so the shell never reads a half-written file or a stale server.
server.listen(0, '127.0.0.1', () => {
  const port = server.address().port;
  const lines = ['JWKS_PORT=' + port, ...Object.entries(tokens).map(([k, v]) => `${k}=${v}`)];
  fs.writeFileSync(TOK + '.tmp', lines.join('\n') + '\n');
  fs.renameSync(TOK + '.tmp', TOK);
  console.log('jwks up on ' + port);
});
NODE_EOF

start_jwks() {
  : >"$TOK_FILE"   # truncate; node rewrites it atomically once it has bound a port
  OIDC_ISS="$OIDC_ISS" OIDC_AUD="$OIDC_AUD" TOK_FILE="$TOK_FILE" HS_SECRET="$HS_SECRET" \
    node "$SERVE_JS" >"$NODELOG" 2>&1 &
  NODE=$!
  # Wait for node to publish the port + tokens (it writes the file only after bind).
  for _ in $(seq 1 100); do
    if grep -q '^JWKS_PORT=' "$TOK_FILE" 2>/dev/null; then
      JWKS_PORT="$(sed -n 's/^JWKS_PORT=//p' "$TOK_FILE")"
      curl -sf "127.0.0.1:$JWKS_PORT/jwks" >/dev/null 2>&1 && return 0
    fi
    sleep 0.1
  done
  return 1
}
start_host() { # start_host [VAR=val ...] — extra environment for the host
  # ADR-0113: an authenticated host defaults to strict; this script's fixtures deploy onto absent objects, so pin implicit (measured: 409 on every deploy otherwise)
  env RESTACT_OBJECT_BINDING=implicit \
  RESTACT_OIDC_ISSUER="$OIDC_ISS" \
  RESTACT_OIDC_JWKS_URL="http://127.0.0.1:$JWKS_PORT/jwks" \
  RESTACT_OIDC_AUDIENCE="$OIDC_AUD" \
  RESTACT_DATA_DIR="$DATA" "$@" \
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
# body <desc> <want-substr> <curl-args...>
# A verb reads a principal as a pairwise identifier, not the token's subject (ADR-0173 D4): relations, not literals.
call() { curl -gs "$@"; }
is_pw() { [[ "$2" =~ ^[A-Za-z0-9_-]{43}$ ]] && ok "$1" || bad "$1 — '$2' is not a pairwise identifier"; }
body() {
  local desc="$1" want="$2"; shift 2
  local out; out="$(curl -gs "$@")"
  case "$out" in *"$want"*) ok "$desc (body ~ '$want')";; *) bad "$desc — body '$out' lacks '$want'";; esac
}

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)

say "Build host + example verbs"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest component demo || { echo "demo build failed"; exit 2; }
build_guest component identity-probe || { echo "identity-probe build failed"; exit 2; }

say "Start local JWKS server (node) + host (RESTACT_OIDC_*, no HS256 secret)"
start_jwks || { echo "jwks server did not start; see $NODELOG"; exit 2; }
# shellcheck disable=SC1090
. "$TOK_FILE"   # sets VALID / VALID_BOB / EXPIRED / WRONGAUD / BADSIG / UNKNOWNKID
start_host || { echo "host did not start; see $LOG"; exit 2; }

AH=(-H "Authorization: Bearer $VALID")
BOBH=(-H "Authorization: Bearer $VALID_BOB")

say "Valid OIDC token establishes the principal (subject/roles/scopes)"
code "upload who:me (alice, public exec)" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$IDENT" "$B/act/modules?verb=who:me&kind=action&exec=public&$WALL"
A1="$(call "${AH[@]}" -X POST --data-binary 'whoami' "$B/act/who:me")"; A2="$(call "${AH[@]}" -X POST --data-binary 'whoami' "$B/act/who:me")"
B1="$(call "${BOBH[@]}" -X POST --data-binary 'whoami' "$B/act/who:me")"
is_pw "alice sees a pairwise subject" "$A1"
is_pw "bob sees a pairwise subject" "$B1"
[ "$A1" = "$A2" ] && ok "alice's two calls read the same identifier" || bad "alice's identifier changed: '$A1' vs '$A2'"
[ "$A1" != "$B1" ] && ok "alice and bob read different identifiers" || bad "alice and bob read the same identifier '$A1'"
body "alice is not anonymous"   "false"  "${AH[@]}" -X POST --data-binary 'anon'   "$B/act/who:me"
body "alice sees her roles"     "editor" "${AH[@]}" -X POST --data-binary 'roles'  "$B/act/who:me"
body "alice sees her scopes"    "write"  "${AH[@]}" -X POST --data-binary 'scopes' "$B/act/who:me"
body "alice's claims are withheld by default" "<none>" "${AH[@]}" -X POST --data-binary 'claim dept' "$B/act/who:me"
body "anonymous sees 'anonymous'" "anonymous" -X POST --data-binary 'whoami' "$B/act/who:me"

say "MOO ownership: the verified subject owns its uploads"
code "upload secret:op owner=alice"   201 "${AH[@]}"   -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=secret:op&kind=action&exec=owner&$WALL"
code "alice (owner) -> 200"           200 "${AH[@]}"   -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "bob (verified, not owner) -> 403" 403 "${BOBH[@]}" -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "anonymous (no token) -> 401"    401 -X POST --data-binary 'echo hi' "$B/act/secret:op"

say "Invalid tokens all fail closed (401), never anonymous"
code "expired token -> 401"      401 -H "Authorization: Bearer $EXPIRED"    -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "wrong-audience -> 401"     401 -H "Authorization: Bearer $WRONGAUD"   -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "bad-signature -> 401"      401 -H "Authorization: Bearer $BADSIG"     -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "unknown-kid -> 401"        401 -H "Authorization: Bearer $UNKNOWNKID" -X POST --data-binary 'echo hi' "$B/act/secret:op"
code "garbage bearer -> 401"     401 -H "Authorization: Bearer not.a.jwt"   -X POST --data-binary 'echo hi' "$B/act/secret:op"

say "Reserved external subjects (restact#325): OIDC, prefix agent:"
stop_host
# The checks below read which subject was accepted, so verbs see real identities here (ADR-0173 D1); the store
# records the mode, so the switch is the operator's act.
RESTACT_DATA_DIR="$DATA" ./target/debug/restactd identity-key mode real >>"$LOG" 2>&1 || { echo "identity-key mode real failed; see $LOG"; exit 2; }
start_host RESTACT_IDENTITY_DISCLOSE_REAL=1 RESTACT_RESERVED_SUBJECT_PREFIXES="agent:" || { echo "host did not restart; see $LOG"; exit 2; }
for t in AGENT COLON SPACE ZWSP; do
  tok="${!t}"
  code "$t who:me -> 401"  401 -H "Authorization: Bearer $tok" -X POST --data-binary 'whoami' "$B/act/who:me"
  code "$t PUT -> 401"     401 -H "Authorization: Bearer $tok" -H 'Content-Type: application/json' -X PUT --data-binary '{"k":"v"}' "$B/act/rxs/$t"
done
body "VALID still works beside the reservation" "alice@corp.example" "${AH[@]}" -X POST --data-binary 'whoami' "$B/act/who:me"
# One refusal body for every rule: the same as a damaged-signature token.
want="$(curl -gs -H "Authorization: Bearer $BADSIG" -X POST --data-binary whoami "$B/act/who:me")"
for t in AGENT COLON SPACE ZWSP; do
  tok="${!t}"; got="$(curl -gs -H "Authorization: Bearer $tok" -X POST --data-binary whoami "$B/act/who:me")"
  [ "$got" = "$want" ] && ok "$t refusal body equals the invalid-token body" || bad "$t refusal body differs: $got"
done

say "RESTACT_EXTERNAL_SUBJECT_ALLOW=colon admits only the colon rule"
stop_host
start_host RESTACT_IDENTITY_DISCLOSE_REAL=1 RESTACT_RESERVED_SUBJECT_PREFIXES="agent:" RESTACT_EXTERNAL_SUBJECT_ALLOW=colon || { echo "host did not restart; see $LOG"; exit 2; }
body "COLON who:me returns the workload subject" "repo:o/r:ref:refs/heads/main" -H "Authorization: Bearer $COLON" -X POST --data-binary 'whoami' "$B/act/who:me"
for t in AGENT SPACE ZWSP; do
  tok="${!t}"
  code "$t still refused under allow=colon" 401 -H "Authorization: Bearer $tok" -X POST --data-binary 'whoami' "$B/act/who:me"
done

say "HS256 beside OIDC: the reserved namespace is served on the same header"
stop_host
start_host RESTACT_IDENTITY_DISCLOSE_REAL=1 RESTACT_RESERVED_SUBJECT_PREFIXES="agent:" RESTACT_JWT_SECRET="$HS_SECRET" || { echo "host did not restart; see $LOG"; exit 2; }
body "HS256 agent:ws:slug is served" "agent:ws:slug" -H "Authorization: Bearer $HS_AGENT" -X POST --data-binary 'whoami' "$B/act/who:me"
code "OIDC AGENT is still refused" 401 -H "Authorization: Bearer $AGENT" -X POST --data-binary 'whoami' "$B/act/who:me"

say "RESTACT_OIDC_ROLES_CLAIM names a nested claim (ADR-0026); HS256 and trusted headers are unchanged"
stop_host
start_host RESTACT_IDENTITY_DISCLOSE_REAL=1 RESTACT_OIDC_ROLES_CLAIM=/realm_access/roles RESTACT_JWT_SECRET="$HS_SECRET" \
  RESTACT_TRUSTED_IDENTITY_HEADER=X-Test-User RESTACT_TRUSTED_ROLES_HEADER=X-Test-Roles \
  || { echo "host did not restart; see $LOG"; exit 2; }
for v in role claim; do
  code "upload $v:op owner=alice" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=$v:op&kind=action&exec=owner&$WALL"
done
code "role:op execute=role:kc-admin" 204 "${AH[@]}" -X PUT -H 'Content-Type: application/json' --data-binary '{"execute":"role:kc-admin"}' "$B/act/role:op/policy"
code "claim:op execute=claim:dept=eng" 204 "${AH[@]}" -X PUT -H 'Content-Type: application/json' --data-binary '{"execute":"claim:dept=eng"}' "$B/act/claim:op/policy"
code "the role in /realm_access/roles opens role:op" 200 -H "Authorization: Bearer $NESTED" -X POST --data-binary 'echo hi' "$B/act/role:op"
code "the role only in roles does not open role:op" 403 -H "Authorization: Bearer $TOPONLY" -X POST --data-binary 'echo hi' "$B/act/role:op"
code "an HS256 token still takes its role from roles" 200 -H "Authorization: Bearer $HS_ROLE" -X POST --data-binary 'echo hi' "$B/act/role:op"
code "an HS256 token takes none from the named claim" 403 -H "Authorization: Bearer $HS_NESTED" -X POST --data-binary 'echo hi' "$B/act/role:op"
code "a trusted roles header still opens role:op" 200 -H 'X-Test-User: grace' -H 'X-Test-Roles: kc-admin' -X POST --data-binary 'echo hi' "$B/act/role:op"
code "claim:dept=eng still matches an OIDC token" 200 -H "Authorization: Bearer $NESTED" -X POST --data-binary 'echo hi' "$B/act/claim:op"

say "RESTACT_OIDC_ROLES_CLAIM under process isolation: the worker gets the same roles"
stop_host
start_host RESTACT_IDENTITY_DISCLOSE_REAL=1 RESTACT_OIDC_ROLES_CLAIM=/realm_access/roles RESTACT_ISOLATION=process \
  || { echo "host did not restart; see $LOG"; exit 2; }
code "isolated: the role in /realm_access/roles opens role:op" 200 -H "Authorization: Bearer $NESTED" -X POST --data-binary 'echo hi' "$B/act/role:op"
code "isolated: the role only in roles does not open role:op" 403 -H "Authorization: Bearer $TOPONLY" -X POST --data-binary 'echo hi' "$B/act/role:op"

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
