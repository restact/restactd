#!/usr/bin/env bash
# moo-smoke.sh — black-box assertions for the REST/ACT MOO, exercised entirely
# over HTTP. Starts its own host (with the JS tier), seeds, then drives the verbs
# as three identities and checks the multiplayer/authoring behavior. Self-contained.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REPO="$(cd "$ROOT/.." && pwd)"
cd "$REPO"
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"

BIN="$REPO/target/debug/restact-host"
JS_RUNNER="$REPO/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"
SECRET="moo-smoke-$$"
DATA="$(mktemp -d "${TMPDIR:-/tmp}/moo-smoke.XXXXXX")"
B="http://127.0.0.1:8080"
PASS=0; FAIL=0; HOST=

say(){ printf '\033[1;33m==>\033[0m %s\n' "$*"; }
ok(){ PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad(){ FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup(){ [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; rm -rf "$DATA"; }
trap cleanup EXIT

b64url(){ openssl base64 -A|tr '+/' '-_'|tr -d '='; }
mint(){ local e h p s; e=$(( $(date +%s)+3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}'|b64url)
  p=$(printf '%s' "{\"sub\":\"$1\",\"exp\":$e}"|b64url)
  s=$(printf '%s' "$h.$p"|openssl dgst -sha256 -hmac "$SECRET" -binary|b64url)
  printf '%s.%s.%s' "$h" "$p" "$s"; }
# cmd <token> <line> -> prints the JSON .lines joined
cmd(){ curl -s -X POST -H "Authorization: Bearer $1" --data-binary "$2" "$B/v1/world:command"; }
has(){ # has <token> <line> <substring> <label>
  local r; r="$(cmd "$1" "$2")"
  case "$r" in *"$3"*) ok "$4";; *) bad "$4 (got: $(printf '%s' "$r"|head -c160))";; esac; }

[ -f "$JS_RUNNER" ] || { echo "JS runner missing — run scripts/build-js-runner.sh" >&2; exit 1; }
[ -x "$BIN" ] || { echo "host not built — cargo build -p restact-host" >&2; exit 1; }
[ -f "$ROOT/seed/world.json" ] || node "$ROOT/tools/import-core.mjs" >/dev/null 2>&1

say "starting host"
pkill -f restact-host 2>/dev/null; sleep 1
# wait for :8080 to be free so we don't bind-collide with a stale host
for _ in $(seq 1 40); do lsof -ti :8080 >/dev/null 2>&1 || break; sleep 0.25; done
lsof -ti :8080 2>/dev/null | xargs -r kill -9 2>/dev/null; sleep 0.5
RESTACT_DATA_DIR="$DATA" RESTACT_JWT_SECRET="$SECRET" \
  RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_SITE_DIR="$ROOT/web" \
  "$BIN" >"$DATA/host.log" 2>&1 &
HOST=$!
for _ in $(seq 1 100); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.2; done
curl -sf "$B/healthz" >/dev/null || { echo "host did not start" >&2; cat "$DATA/host.log"; exit 1; }

say "seeding"
MOO_BASE="$B" RESTACT_JWT_SECRET="$SECRET" bash "$ROOT/scripts/seed.sh" >"$DATA/seed.log" 2>&1 \
  && ok "seed.sh completed" || { bad "seed.sh failed"; cat "$DATA/seed.log"; }

WIZ=$(mint wizard); P1=$(mint player1); P2=$(mint player2)

say "JS tier registered"
curl -s "$B/.well-known/restact" | grep -q 'text/javascript' && ok "discovery advertises text/javascript" || bad "no JS tier"

say "look + world state"
has "$WIZ" "look" "The Living Room" "wizard looks at the Living Room"
has "$WIZ" "look" "Exits:" "room shows exits"

say "movement"
has "$P1" "north" "The Garden" "player1 walks north to the Garden"
has "$P1" "look" "red rose" "garden contains the rose"
has "$P1" "south" "Living Room" "player1 walks back south"

say "multiplayer: say broadcasts via room log"
cmd "$P1" "north" >/dev/null   # P1 to garden
cmd "$P2" "say anyone there?" >/dev/null   # P2 speaks in Living Room
EV="$(curl -s -H "Authorization: Bearer $WIZ" "$B/v1/world:events?input=1001:0")"
case "$EV" in *"anyone there?"*) ok "say appears in the room event log";; *) bad "say not in log (got: $(printf '%s' "$EV"|head -c160))";; esac

say "presence / who"
WHO="$(cmd "$WIZ" "who")"
case "$WHO" in *"Ari"*) ok "who lists Ari";; *) bad "who missing Ari";; esac

say "build verbs: dig / describe / create"
has "$WIZ" "dig east to The Vault" "The Vault" "dig carves a new room"
cmd "$WIZ" "east" >/dev/null
has "$WIZ" "describe here as A cold stone vault." "set" "describe sets the room description"
has "$WIZ" "look" "cold stone vault" "new description renders"
has "$WIZ" "create a brass key" "brass key" "create makes a thing"
has "$WIZ" "get brass key" "take" "get picks it up"
has "$WIZ" "inventory" "brass key" "inventory shows the key"

say "HEADLINE: a player live-authors a verb (untrusted upload), then invokes it"
LIB="$(cat "$ROOT/verbs/_lib.js")"
SRC='function invoke(input){ var me=actorId(),st=S(); return out(["spin! id="+me]); }'
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: text/javascript' \
  -H "Authorization: Bearer $P1" --data-binary "$LIB
$SRC" "$B/v1/modules?verb=world:spin&kind=action&lang=text/javascript")
[ "$CODE" = 201 ] && ok "player1 deployed world:spin ($CODE)" || bad "deploy failed ($CODE)"
SPIN="$(curl -s -X POST -H "Authorization: Bearer $P1" "$B/v1/world:spin")"
case "$SPIN" in *spin!*) ok "player1 invoked their own new verb";; *) bad "invoke failed (got: $SPIN)";; esac

say "sandbox holds: malicious upload has no network"
curl -s -o /dev/null -H 'Content-Type: text/javascript' -H "Authorization: Bearer $P1" \
  --data-binary 'function invoke(i){return fetch("http://x");}' \
  -X POST "$B/v1/modules?verb=world:evil&kind=function&lang=text/javascript"
EVIL="$(curl -s -H "Authorization: Bearer $P1" "$B/v1/world:evil")"
case "$EVIL" in *"fetch is not defined"*) ok "fetch is undefined in the sandbox";; *) bad "sandbox leak? (got: $(printf '%s' "$EVIL"|head -c120))";; esac

say "SPA + assets are served"
curl -sf "$B/moo" | grep -q 'REST/ACT MOO' && ok "GET /moo serves the SPA" || bad "/moo not served"
curl -sf "$B/moo-tokens.json" | grep -q 'identities' && ok "GET /moo-tokens.json served" || bad "tokens not served"
curl -sf "$B/moo-lib.js" | grep -q 'function S()' && ok "GET /moo-lib.js served" || bad "lib not served"

echo
printf '\033[1m%d passed, %d failed\033[0m\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
