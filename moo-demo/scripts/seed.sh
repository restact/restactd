#!/usr/bin/env bash
# seed.sh — bootstrap the IDIOMATIC REST/ACT MOO over plain HTTP against a running
# host. Nothing here is MOO-specific host code: it is all the documented REST/ACT
# surface — `POST /v1/modules` (deploy verbs), `PUT /v1/<obj>` (the data plane /
# nouns), `PUT /v1/<obj>:<verb>/props` (declared property ACLs), and minted bearer
# tokens. Each MOO object is a real object at `moo/<id>` (players at
# `moo/u/<subject>`); verbs are bound to entity patterns (`moo/{id}:look`) so one
# deployment serves every object via the host's ancestor-walk resolution.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
B="${MOO_BASE:-http://127.0.0.1:8080}"
SECRET="${RESTACT_JWT_SECRET:-moo-demo-secret}"
VERBS="$ROOT/verbs"
LIB="$VERBS/_lib.js"
OBJ="$ROOT/seed/objects.json"

[ -f "$OBJ" ] || { echo "missing $OBJ — run: node $ROOT/tools/to-objects.mjs" >&2; exit 1; }
[ -f "$LIB" ] || { echo "missing $LIB" >&2; exit 1; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
# mint <sub> [rolesJSON]
mint() { local sub="$1" roles="${2:-}" exp h p claims sig
  exp=$(( $(date +%s) + 86400 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  if [ -n "$roles" ]; then claims="{\"sub\":\"$sub\",\"roles\":$roles,\"exp\":$exp}"
  else claims="{\"sub\":\"$sub\",\"exp\":$exp}"; fi
  p=$(printf '%s' "$claims" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }

echo "==> waiting for host at $B"
for _ in $(seq 1 100); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.2; done
curl -sf "$B/healthz" >/dev/null || { echo "host not responding at $B" >&2; exit 1; }

# The wizard token carries roles:["wizard"] -> the host maps it to Principal.roles,
# so `role:wizard` property ACLs and admin verbs are enforced by the host (ADR-0007).
WIZ="$(mint wizard '["wizard"]')"
P1="$(mint player1)"; P2="$(mint player2)"

# ----- deploy verbs ---------------------------------------------------------
# deploy <route> <kind> [extra-query]   source = _lib.js + verbs/<base>.js
deploy_js() { local route="$1" kind="$2" extra="${3:-}" base="$4"
  local enc q body code
  enc="${route//\{/%7B}"; enc="${enc//\}/%7D}"
  q="verb=${enc}&kind=${kind}&lang=text/javascript"; [ -n "$extra" ] && q="${q}&${extra}"
  body="$(cat "$LIB" "$VERBS/${base}.js")"
  code=$(curl -s -o /dev/null -w '%{http_code}' -X POST \
    -H 'Content-Type: text/javascript' -H "Authorization: Bearer $WIZ" \
    --data-binary "$body" "$B/v1/modules?${q}")
  printf '    %-26s %-8s -> %s\n' "$route" "$kind" "$code"
  [ "$code" = 201 ] || [ "$code" = 200 ] || { echo "deploy $route failed ($code)" >&2; return 1; }
}
deploy_py() { local route="$1" kind="$2" base="$3" enc q code
  enc="${route//\{/%7B}"; enc="${enc//\}/%7D}"
  q="verb=${enc}&kind=${kind}&lang=text/x-python"
  code=$(curl -s -o /dev/null -w '%{http_code}' -X POST \
    -H 'Content-Type: text/x-python' -H "Authorization: Bearer $WIZ" \
    --data-binary "@$VERBS/${base}.py" "$B/v1/modules?${q}")
  printf '    %-26s %-8s -> %s (python)\n' "$route" "$kind" "$code"
  [ "$code" = 201 ] || [ "$code" = 200 ] || { echo "deploy $route failed ($code)" >&2; return 1; }
}

echo "==> deploying verbs (POST /v1/modules)"
# --- Inheritance & override (ADR-0005 ancestor-walk resolution) ----------
# Objects live under prototype subtrees (moo/room/<id>, moo/thing/<id>,
# moo/exit/<id>, players at moo/u/<subject>). A GENERIC base verb on the `moo`
# collection is inherited by EVERY object beneath it; more-specific definitions
# OVERRIDE it by DEPTH (the ancestor walk takes the deepest match first). This is
# the central MOO idea ($root -> $room -> a single object) made real.
deploy_js 'moo:look'    function '' look          # generic base: all objects
deploy_py 'moo:examine' function    examine       # generic base, in Python
deploy_js 'moo/room:look' function '' look-room   # prototype override: rooms
deploy_js 'moo/thing/1005:look' function '' look-notebook  # instance override: the notebook
# Mutating verbs (actions, POST) — self-write; go/take/drop compose events:post.
deploy_js 'moo/thing:take' action 'calls=events:post' take
deploy_js 'moo/thing:drop' action 'calls=events:post' drop
deploy_js 'moo/thing:put'  action 'calls=events:post' put    # put <thing> in <container>
deploy_js 'moo/thing:give' action 'calls=events:post' give   # give <thing> to <player>
deploy_js 'moo/thing:ritual' action 'calls=events:post' ritual  # async-operations (Prefer: respond-async)
deploy_js 'moo/u:go'       action 'calls=events:post' go
# A BESPOKE per-object verb: the scarlet cockatoo carries its own `poke` (classic
# LambdaMOO). Deployed on the single object moo/thing/1007, discovered + dispatched
# dynamically by the client from the object's advertised verbs.
deploy_js 'moo/thing/1007:poke' action 'calls=events:post' poke
# Admin verb: exec=owner -> only the wizard (the verb's owner) may invoke it (403 else).
deploy_js 'moo:recycle' action 'exec=owner' recycle
# Fixed collection verbs (exact-name compose targets / direct REST).
deploy_js 'events:post'       action   '' events-post
deploy_js 'events:feed'       function '' events-feed
deploy_js 'registry:allocate' action   '' allocate
deploy_js 'moo:parse'         function '' parse
# Carrier verb for the meta object's declared property ACLs (also returns config).
deploy_js 'meta:config'       function '' meta-config

# ----- declare meta property ACLs (authorization showcase) ------------------
# spawn/firstRoom are world-readable but writable only by role:wizard; `secret` is
# readable only by role:wizard (so it is filtered out of a player's GET /v1/meta and
# GET /v1 listing — listing ⊆ readable, ADR-0028/0029).
echo "==> declaring meta property ACLs (PUT /v1/meta:config/props)"
META_PROPS='[
  {"name":"spawn","acl":{"read":["public"],"write":["role:wizard"]}},
  {"name":"firstRoom","acl":{"read":["public"],"write":["role:wizard"]}},
  {"name":"secret","acl":{"read":["role:wizard"],"write":["role:wizard"]}}
]'
code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT \
  -H 'Content-Type: application/json' -H "Authorization: Bearer $WIZ" \
  --data-binary "$META_PROPS" "$B/v1/meta:config/props")
echo "    meta props -> $code"

# ----- declare an INHERITED default property (ADR-0031) ---------------------
# `aura` is declared on the root verb `moo:examine` with `inherit:true` + a
# default, so EVERY object under moo inherits "an unremarkable presence." until it
# stores its own value (e.g. `PUT /v1/moo/thing/1006 {"aura":"a rosy glow"}`). The
# examine verb reads it via obj.get; the inherited value also appears in the
# data-plane representation. (`inherit` is required for value inheritance — a bare
# `default` is otherwise only the verb-read fallback, ADR-0031.)
echo "==> declaring an inherited default property: aura (PUT /v1/moo:examine/props)"
AURA_PROPS='[{"name":"aura","default":"an unremarkable presence.","inherit":true,"acl":{"read":["public"],"write":["public"]}}]'
code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT \
  -H 'Content-Type: application/json' -H "Authorization: Bearer $WIZ" \
  --data-binary "$AURA_PROPS" "$B/v1/moo:examine/props")
echo "    aura prop -> $code"

# ----- seed object data (PUT each noun, as the wizard = first-writer/owner) --
echo "==> seeding objects (PUT /v1/moo/<id>)"
node -e '
const fs=require("fs");
const d=JSON.parse(fs.readFileSync(process.argv[1],"utf8"));
for(const r of d.objects){ process.stdout.write(r.path+"\t"+JSON.stringify(r.props)+"\n"); }
' "$OBJ" | while IFS=$'\t' read -r path props; do
  code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT \
    -H 'Content-Type: application/json' -H "Authorization: Bearer $WIZ" \
    --data-binary "$props" "$B/v1/$path")
  [ "$code" = 204 ] || [ "$code" = 200 ] || echo "    WARN PUT /v1/$path -> $code" >&2
done
echo "    seeded $(node -e 'console.log(JSON.parse(require("fs").readFileSync(process.argv[1])).objects.length)' "$OBJ") objects"

# meta + registry config objects.
SPAWN="$(node -e 'console.log(JSON.parse(require("fs").readFileSync(process.argv[1])).meta.spawn)' "$OBJ")"
FIRST="$(node -e 'console.log(JSON.parse(require("fs").readFileSync(process.argv[1])).meta.firstRoom)' "$OBJ")"
NEXT="$(node -e 'console.log(JSON.parse(require("fs").readFileSync(process.argv[1])).registry.next)' "$OBJ")"
curl -s -o /dev/null -X PUT -H 'Content-Type: application/json' -H "Authorization: Bearer $WIZ" \
  --data-binary "{\"spawn\":\"$SPAWN\",\"firstRoom\":\"$FIRST\",\"secret\":\"the wizard's private note\"}" "$B/v1/meta"
curl -s -o /dev/null -X PUT -H 'Content-Type: application/json' -H "Authorization: Bearer $WIZ" \
  --data-binary "{\"next\":\"$NEXT\"}" "$B/v1/registry"
echo "    meta spawn=$SPAWN firstRoom=$FIRST ; registry next=$NEXT"

# ----- connect the demo players (each PUTs their OWN player object = join) ---
echo "==> connecting demo players (PUT /v1/moo/u/<subject>)"
join() { local tok="$1" subj="$2" nm="$3" code
  code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT \
    -H 'Content-Type: application/json' -H "Authorization: Bearer $tok" \
    --data-binary "{\"name\":\"$nm\",\"subject\":\"$subj\",\"class\":\"player\",\"location\":\"$SPAWN\"}" \
    "$B/v1/moo/u/$subj")
  printf '    %-8s %-8s -> %s\n' "$nm" "$subj" "$code"; }
join "$WIZ" wizard  Wizard
join "$P1"  player1 Ari
join "$P2"  player2 Bex

# ----- tokens + lib for the SPA --------------------------------------------
echo "==> writing web/moo-tokens.json + web/moo-lib.js"
mkdir -p "$ROOT/web"
cat > "$ROOT/web/moo-tokens.json" <<JSON
{
  "note": "DEMO ONLY — pre-minted HS256 tokens for the identity switcher. Do not ship.",
  "identities": [
    { "label": "Wizard", "subject": "wizard",  "roles": ["wizard"], "token": "$WIZ" },
    { "label": "Ari",    "subject": "player1", "roles": [], "token": "$P1" },
    { "label": "Bex",    "subject": "player2", "roles": [], "token": "$P2" }
  ]
}
JSON
cp "$LIB" "$ROOT/web/moo-lib.js"

echo "==> done. Try:"
echo "    curl -s '$B/v1?filter=location=$SPAWN&read_mask=name,class' -H \"Authorization: Bearer \$WIZ\" | jq"
echo "    curl -s '$B/v1/$SPAWN:look' -H \"Authorization: Bearer \$WIZ\" | jq"
