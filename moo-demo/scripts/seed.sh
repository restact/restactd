#!/usr/bin/env bash
# seed.sh — bootstrap the MOO over plain REST/ACT HTTP against a running host.
#   1. PUT the imported world state onto the central `world` object (data plane).
#   2. POST every `world:<verb>` (each = _lib.js + verbs/<name>.js) to /v1/modules.
#   3. Mint demo HS256 tokens (wizard/player1/player2) and write them where the SPA
#      can read them (web/moo-tokens.json), then connect the demo players.
# Nothing here is MOO-specific host code: it is all the documented REST/ACT surface.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
B="${MOO_BASE:-http://127.0.0.1:8080}"
SECRET="${RESTACT_JWT_SECRET:-moo-demo-secret}"
WORLD="$ROOT/seed/world.json"
VERBS="$ROOT/verbs"
LIB="$VERBS/_lib.js"

[ -f "$WORLD" ] || { echo "missing $WORLD — run: node $ROOT/tools/import-core.mjs" >&2; exit 1; }
[ -f "$LIB" ]   || { echo "missing $LIB" >&2; exit 1; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 86400 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }

echo "==> waiting for host at $B"
for _ in $(seq 1 100); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.2; done
curl -sf "$B/healthz" >/dev/null || { echo "host not responding at $B" >&2; exit 1; }

WIZ="$(mint wizard)"

echo "==> seeding world state (PUT /v1/world)"
code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT \
  -H 'Content-Type: application/json' -H "Authorization: Bearer $WIZ" \
  --data-binary @"$WORLD" "$B/v1/world")
echo "    PUT /v1/world -> $code"
[ "$code" = 204 ] || [ "$code" = 200 ] || { echo "world seed failed ($code)" >&2; exit 1; }

# verb -> kind. Functions are read-only (safe/cacheable); the rest are actions.
deploy() { # deploy <name> <kind> [calls]
  local name="$1" kind="$2" calls="${3:-}" q
  q="verb=world:${name}&kind=${kind}&lang=text/javascript"
  [ -n "$calls" ] && q="${q}&calls=${calls}"
  local body; body="$(cat "$LIB" "$VERBS/${name}.js")"
  local code; code=$(curl -s -o /dev/null -w '%{http_code}' -X POST \
    -H 'Content-Type: text/javascript' -H "Authorization: Bearer $WIZ" \
    --data-binary "$body" "$B/v1/modules?${q}")
  printf '    world:%-10s %-8s -> %s\n' "$name" "$kind" "$code"
  [ "$code" = 201 ] || [ "$code" = 200 ] || { echo "deploy world:$name failed ($code)" >&2; return 1; }
}

CALLS="world:look,world:say,world:go,world:get,world:drop,world:dig,world:create,world:describe,world:who,world:page,world:emote,world:inventory,world:examine"

echo "==> deploying verbs (POST /v1/modules)"
deploy command   action  "$CALLS"
deploy join      action
deploy look      function
deploy say       action
deploy emote     action
deploy go        action
deploy get       action
deploy drop      action
deploy inventory function
deploy examine   function
deploy create    action
deploy dig       action
deploy describe  action
deploy who       function
deploy page      action
deploy events    function

echo "==> minting demo tokens -> web/moo-tokens.json"
mkdir -p "$ROOT/web"
P1="$(mint player1)"; P2="$(mint player2)"
cat > "$ROOT/web/moo-tokens.json" <<JSON
{
  "note": "DEMO ONLY — pre-minted HS256 tokens for the identity switcher. Do not ship.",
  "identities": [
    { "label": "Wizard",  "subject": "wizard",  "token": "$WIZ" },
    { "label": "Player 1", "subject": "player1", "token": "$P1" },
    { "label": "Player 2", "subject": "player2", "token": "$P2" }
  ]
}
JSON
echo "    wrote $ROOT/web/moo-tokens.json"
cp "$LIB" "$ROOT/web/moo-lib.js"   # served as /moo-lib.js so @program can prepend helpers
echo "    wrote $ROOT/web/moo-lib.js"

echo "==> connecting demo players (world:join)"
for who in "$WIZ:Wizard" "$P1:Ari" "$P2:Bex"; do
  tok="${who%%:*}"; nm="${who##*:}"
  curl -s -X POST -H "Authorization: Bearer $tok" -H 'Content-Type: application/json' \
    --data-binary "{\"name\":\"$nm\"}" "$B/v1/world:join" >/dev/null
  echo "    joined $nm"
done

echo "==> done. Try:"
echo "    curl -s -X POST -H 'Authorization: Bearer \$WIZ' --data 'look' $B/v1/world:command | jq"
