#!/usr/bin/env bash
# moo-smoke.sh — black-box assertions for the idiomatic REST/ACT MOO, exercised
# entirely over HTTP. Starts its own host (JS + Python tiers), seeds the per-object
# world, then drives the real REST/ACT surface — per-object nouns under prototype
# subtrees (GET/PUT /v1/moo/room/<id>, /v1/moo/thing/<id>, players at
# /v1/moo/u/<subject>), inheritance/override via the ancestor walk, prototype +
# bespoke verbs (GET function, POST action), the full put/give grammar, property-
# value defaults (ADR-0031), async-operations (Prefer: respond-async, owner-scoped),
# the AIP-160 object query, the adversary sandbox (contained hostile uploads), and
# host-enforced authorization — as three identities. Self-contained: asserts behavior.
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REPO="$(cd "$ROOT/.." && pwd)"
cd "$REPO"
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"

BIN="$REPO/target/debug/restact-host"
JS_RUNNER="$REPO/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"
PY_RUNNER="$REPO/examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm"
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
mint(){ local sub="$1" roles="${2:-}" e h p c s; e=$(( $(date +%s)+3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}'|b64url)
  if [ -n "$roles" ]; then c="{\"sub\":\"$sub\",\"roles\":$roles,\"exp\":$e}"; else c="{\"sub\":\"$sub\",\"exp\":$e}"; fi
  p=$(printf '%s' "$c"|b64url); s=$(printf '%s' "$h.$p"|openssl dgst -sha256 -hmac "$SECRET" -binary|b64url)
  printf '%s.%s.%s' "$h" "$p" "$s"; }

g(){ curl -s -H "Authorization: Bearer $1" "$B$2"; }
p(){ curl -s -X POST -H "Authorization: Bearer $1" --data "$3" "$B$2"; }
code_pu(){ curl -s -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $1" -H 'Content-Type: application/json' --data "$3" "$B$2"; }
code_p(){ curl -s -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $1" --data "$3" "$B$2"; }
hasc(){ case "$1" in *"$2"*) ok "$3";; *) bad "$3 (got: $(printf '%s' "$1"|head -c160))";; esac; }

[ -f "$JS_RUNNER" ] || { echo "JS runner missing — run scripts/build-js-runner.sh" >&2; exit 1; }
[ -f "$PY_RUNNER" ] || { echo "Python runner missing — run scripts/build-py-runner.sh" >&2; exit 1; }
[ -x "$BIN" ] || { echo "host not built — cargo build -p restact-host" >&2; exit 1; }
[ -f "$ROOT/seed/world.json" ] || node "$ROOT/tools/import-core.mjs" >/dev/null 2>&1
node "$ROOT/tools/to-objects.mjs" >/dev/null 2>&1

say "starting host (JS + Python tiers)"
pkill -f restact-host 2>/dev/null; sleep 1
for _ in $(seq 1 40); do lsof -ti :8080 >/dev/null 2>&1 || break; sleep 0.25; done
lsof -ti :8080 2>/dev/null | xargs -r kill -9 2>/dev/null; sleep 0.5
RESTACT_DATA_DIR="$DATA" RESTACT_JWT_SECRET="$SECRET" \
RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_PY_RUNNER_WASM="$PY_RUNNER" \
RESTACT_SITE_DIR="$ROOT/web" RESTACT_BIND=127.0.0.1:8080 \
  "$BIN" >"$DATA/host.log" 2>&1 &
HOST=$!
for _ in $(seq 1 80); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.25; done
curl -sf "$B/healthz" >/dev/null || { echo "host did not start" >&2; cat "$DATA/host.log"; exit 1; }

say "seeding"
MOO_BASE="$B" RESTACT_JWT_SECRET="$SECRET" bash "$ROOT/scripts/seed.sh" >"$DATA/seed.log" 2>&1 \
  || { echo "seed failed" >&2; tail "$DATA/seed.log"; exit 1; }

WIZ="$(mint wizard '["wizard"]')"; P1="$(mint player1)"; P2="$(mint player2)"
SPAWN="$(g "$WIZ" /v1/meta | python3 -c 'import sys,json;print(json.load(sys.stdin).get("spawn","moo/1001"))')"

say "discovery advertises object-query + python"
hasc "$(g "$WIZ" /.well-known/restact)" '"object-query"' "discovery: object-query feature"
hasc "$(g "$WIZ" /.well-known/restact)" 'text/x-python' "discovery: python tier present"

say "nouns — verb types GET / PUT"
hasc "$(g "$WIZ" "/v1/$SPAWN")" 'Living Room' "GET /v1/<spawn> reads the noun"
hasc "$(g "$WIZ" "/v1/$SPAWN:look")" 'Living Room' "GET /v1/<spawn>:look (function)"
code_pu "$WIZ" "/v1/$SPAWN" '{"description":"A newly-redecorated room."}' >/dev/null
hasc "$(g "$WIZ" "/v1/$SPAWN")" 'newly-redecorated' "PUT describe round-trips via GET (verb-types)"

say "inheritance & override — ancestor-walk resolution (ADR-0005)"
hasc "$(g "$WIZ" "/v1/$SPAWN:look")" '"via":"moo/room:look"' "room resolves the moo/room:look prototype override"
hasc "$(g "$WIZ" /v1/moo/thing/1006:look)" '"via":"moo:look"' "a thing inherits the generic moo:look base"
hasc "$(g "$WIZ" /v1/moo/thing/1005:look)" '"via":"moo/thing/1005:look"' "the notebook resolves its per-instance look override"

say "programming — Python verb tier"
hasc "$(g "$P1" "/v1/moo/thing/1006:examine")" 'Python verb tier' "examine.py (text/x-python) runs"

say "property-value inheritance — declared default + override (ADR-0031)"
hasc "$(g "$P1" /v1/moo/thing/1006:examine)" 'unremarkable presence' "examine reads the inherited aura default (obj.get)"
hasc "$(g "$P1" /v1/moo/thing/1006)" 'unremarkable presence' "the default also appears in the data-plane representation"
code_pu "$WIZ" /v1/moo/thing/1006 '{"aura":"a rosy glow"}' >/dev/null
hasc "$(g "$P1" /v1/moo/thing/1006:examine)" 'rosy glow' "a stored value overrides the inherited default"
hasc "$(g "$P1" /v1/moo/thing/1005:examine)" 'unremarkable presence' "a different thing still shows the default"

say "query — AIP-160 filter (ADR-0029)"
CONTENTS="$(g "$P1" "/v1?filter=location=$SPAWN&read_mask=name,class")"
hasc "$CONTENTS" 'moo/thing/1005' "filter=location lists room contents"
hasc "$CONTENTS" '"class":"exit"' "filter projects exit via read_mask"
hasc "$(g "$P1" '/v1?filter=oops')" 'invalid-filter' "malformed filter -> 400 problem"

say "movement — go.js publishes onEnter/onLeave via event.publish (ADR-0039), tailed via SSE"
code_pu "$P1" "/v1/moo/u/player1" "{\"name\":\"Ari\",\"subject\":\"player1\",\"class\":\"player\",\"location\":\"$SPAWN\"}" >/dev/null
hasc "$(p "$P1" /v1/moo/u/player1:go 'moo/exit/1003')" '"to":"moo/room/1002"' "go follows exit (self-write location)"
hasc "$(g "$P1" /v1/moo/u/player1)" '"location":"moo/room/1002"' "player location persisted"
# The host stays general (it knows nothing about rooms): the `go` verb itself
# publishes onEnter on the destination room via the event capability. An SSE GET
# (Accept: text/event-stream) replays the ring buffer.
SSE="$(curl -s -N --max-time 1 -H 'Accept: text/event-stream' "$B/v1/moo/room/1002" 2>/dev/null || true)"
hasc "$SSE" 'onEnter' "movement publishes onEnter, delivered over SSE (ADR-0039)"
hasc "$SSE" 'moo/u/player1' "onEnter event names who entered"

say "events — SSE read-ACL gate"
# A never-created object is ABSENT even though `moo/*` declares an inheritable `aura`
# default: existence is "has its own stored data" (ADR-0031), so the SSE gate (which
# reuses the data-plane read) returns 404 and never opens a stream. `--max-time` is a
# belt-and-suspenders guard so a future regression can't hang the suite on a stream.
hasc "$(curl -s --max-time 3 -o /dev/null -w '%{http_code}' -H 'Accept: text/event-stream' "$B/v1/moo/does-not-exist")" '404' "SSE on an unreadable/absent topic -> 404"

say "concurrency — conditional requests on the data plane (If-Match -> 412)"
ETAG="$(curl -s -D - -o /dev/null -H "Authorization: Bearer $WIZ" "$B/v1/$SPAWN" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')"
hasc "$ETAG" '"' "GET /v1/<obj> returns an ETag"
STALE='"sha256:0000000000000000000000000000000000000000000000000000000000000000"'
hasc "$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $WIZ" -H 'Content-Type: application/json' -H "If-Match: $STALE" --data '{"description":"x"}' "$B/v1/$SPAWN")" '412' "stale If-Match PUT -> 412 precondition-failed"
hasc "$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $WIZ" -H 'Content-Type: application/json' -H "If-Match: $ETAG" --data '{"description":"fresh"}' "$B/v1/$SPAWN")" '204' "matching If-Match PUT -> 204"

say "things — take / drop (self-write on the thing)"
hasc "$(p "$P1" /v1/moo/thing/1006:take '')" 'You take' "take a thing in the room"
hasc "$(g "$P1" /v1/moo/thing/1006)" '"location":"moo/u/player1"' "thing now in inventory"
hasc "$(p "$P1" /v1/moo/thing/1006:drop '')" 'You drop' "drop the thing"

say "custom per-object verb — the cockatoo's bespoke :poke (discovered, dispatched)"
hasc "$(p "$P1" /v1/moo/thing/1007:poke '')" 'You poke' "the cockatoo's per-object :poke fires"
hasc "$(code_p "$P1" /v1/moo/thing/1006:poke '')" '404' "poke on a thing WITHOUT :poke -> 404 (per-object binding)"

say "chat — events:post (guest event.publish) -> SSE, room derived from caller"
p "$P1" /v1/events:post '{"kind":"say","text":"hello garden"}' >/dev/null
SSE2="$(curl -s -N --max-time 1 -H 'Accept: text/event-stream' "$B/v1/moo/room/1002" 2>/dev/null || true)"
hasc "$SSE2" 'hello garden' "say is published to the room topic, delivered over SSE"
hasc "$(p "$P1" /v1/events:post '{"kind":"page","to":"player2","text":"psst"}')" '"ok":true' "page publishes to the recipient's own topic"

say "grammar — put <thing> in <container>, give <thing> to <player> (verb dobj prep iobj)"
p "$P1" /v1/moo/u/player1:go 'moo/exit/1004' >/dev/null   # Garden -> Living Room (south)
p "$P1" /v1/moo/thing/1005:take '' >/dev/null             # hold the notebook
hasc "$(p "$P1" /v1/moo/thing/1005:put 'moo/thing/1007')" 'You put' "put notebook in the cockatoo (get-at on a 2nd object)"
hasc "$(g "$P1" /v1/moo/thing/1005)" '"location":"moo/thing/1007"' "notebook re-homed into the container"
CN="$(p "$P1" /v1/registry:allocate '' | python3 -c 'import sys,json;print(json.load(sys.stdin)["num"])')"
code_pu "$P1" "/v1/moo/thing/$CN" "{\"name\":\"a coin\",\"class\":\"thing\",\"location\":\"$SPAWN\"}" >/dev/null
p "$P1" "/v1/moo/thing/$CN:take" '' >/dev/null
hasc "$(p "$P1" "/v1/moo/thing/$CN:give" 'moo/u/player2')" 'You give' "give the coin to Bex (recipient in-room)"
hasc "$(g "$P1" "/v1/moo/thing/$CN")" '"location":"moo/u/player2"' "coin now held by Bex"

say "AUTHZ — ownership (undeclared props, first-writer)"
hasc "$(code_pu "$P1" "/v1/$SPAWN" '{"description":"hax"}')" '403' "non-owner PUT describe -> 403"
NID="$(p "$P1" /v1/registry:allocate '' | python3 -c 'import sys,json;print("moo/thing/%s"%json.load(sys.stdin)["num"])')"
hasc "$(code_pu "$P1" "/v1/$NID" '{"name":"gizmo","class":"thing","location":"moo/room/1002"}')" '204' "creator PUTs own new object -> 204"
hasc "$(code_pu "$P1" "/v1/$NID" '{"description":"mine"}')" '204' "creator edits own object -> 204"

say "AUTHZ — role:wizard property ACLs (declared on meta)"
hasc "$(code_pu "$P1" /v1/meta '{"spawn":"moo/9"}')" '403' "non-wizard PUT meta.spawn -> 403"
hasc "$(code_pu "$WIZ" /v1/meta '{"spawn":"moo/1001"}')" '204' "wizard PUT meta.spawn -> 204"
case "$(g "$P1" /v1/meta)" in *secret*) bad "player GET /v1/meta leaks secret";; *) ok "player GET /v1/meta omits role:wizard secret";; esac
hasc "$(g "$WIZ" /v1/meta)" 'secret' "wizard GET /v1/meta includes secret"

say "AUTHZ — exec=owner admin verb (inherited generic moo:recycle)"
hasc "$(code_p "$P1" /v1/moo/thing/1005:recycle '')" '403' "non-owner recycle -> 403 (exec=owner)"
hasc "$(p "$WIZ" /v1/moo/thing/1005:recycle '')" 'recycle' "wizard recycle -> ok"

say "programming — live verb authoring on a per-object pattern"
WAVE='function invoke(input){ return { lines: ["You wave at "+(caller.subject()||"someone")+"."] }; }'
hasc "$(curl -s -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $P1" -H 'Content-Type: text/javascript' --data-binary "$WAVE" "$B/v1/modules?verb=moo/u/%7Bid%7D:wave&kind=action&lang=text/javascript")" '201' "deploy live verb moo/u/{id}:wave"
hasc "$(p "$P1" /v1/moo/u/player1:wave '')" 'You wave' "invoke the live-authored verb"

say "verbs are objects — @show reads code/policy/meta (ADR-0006)"
hasc "$(g "$WIZ" /v1/events:post/meta)" '"kind"' "GET <verb>/meta returns the descriptor"
hasc "$(g "$WIZ" '/v1/moo/u/%7Bid%7D:wave/code')" 'invoke' "GET <verb>/code returns the source"

say "reactive profile — onChange runs as the OWNER on a data-plane write (ADR-0039)"
# A GENERAL data-plane lifecycle hook (onCreate/onChange/onDelete), not a MOO read-
# hook. Deployed inline (no _lib.js prepended). It PUBLISHES (no self-write), so it
# never re-triggers itself, and runs under registrant authority (as player1).
ONCHANGE='function invoke(input){ publish("moo/u/player1","system","{\"kind\":\"system\",\"text\":\"player1 profile changed\"}"); return {ok:true}; }'
hasc "$(curl -s -o /dev/null -w '%{http_code}' -X POST -H "Authorization: Bearer $P1" -H 'Content-Type: text/javascript' --data-binary "$ONCHANGE" "$B/v1/modules?verb=moo/u/player1:onChange&kind=action&lang=text/javascript")" '201' "player authors onChange on their OWN object"
# A data-plane PUT to player1 fires onChange; the hook publishes to player1's topic.
code_pu "$P1" "/v1/moo/u/player1" "{\"name\":\"Ari\",\"subject\":\"player1\",\"class\":\"player\",\"location\":\"$SPAWN\",\"mood\":\"curious\"}" >/dev/null
SSEME="$(curl -s -N --max-time 1 -H 'Accept: text/event-stream' "$B/v1/moo/u/player1" 2>/dev/null || true)"
hasc "$SSEME" 'profile changed' "onChange fired on the data-plane write, published over SSE (registrant authority)"

say "async-operations — Prefer: respond-async -> 202 + Location, owner-scoped poll (ADR-0031)"
RH="$(curl -s -D - -o /dev/null -X POST -H "Authorization: Bearer $P1" -H 'Prefer: respond-async' --data '' "$B/v1/moo/thing/1006:ritual" | tr -d '\r')"
OPLOC="$(printf '%s' "$RH" | awk 'tolower($1)=="location:"{print $2}')"
hasc "$(printf '%s' "$RH" | head -1)" '202' "ritual returns 202 Accepted"
hasc "$OPLOC" '/operations/' "202 carries a Location: /operations/{id}"
sleep 0.5
hasc "$(g "$P1" "$OPLOC")" '"done":true' "owner polls the operation -> done"
hasc "$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $P2" "$B$OPLOC")" '404' "a NON-owner polling the operation -> 404 (owner-scoped)"

say "sandbox — untrusted uploads are contained (the threat model, made visible)"
deploy_evil(){ curl -s -o /dev/null -X POST -H "Authorization: Bearer $P1" -H 'Content-Type: text/javascript' \
  --data-binary "$3" "$B/v1/modules?verb=sandbox:$1&kind=action&lang=text/javascript$2"; }
deploy_evil loop '&calls=events:post' 'function invoke(i){ while(true){} }'
hasc "$(code_p "$P1" /v1/sandbox:loop '')" '429' "infinite loop -> 429 (CPU budget / metering)"
deploy_evil net '' 'function invoke(i){ try{ fetch("http://evil/x"); return {egress:"OK"}; }catch(e){ return {egress:"blocked"}; } }'
hasc "$(p "$P1" /v1/sandbox:net '')" '"egress":"blocked"' "fetch() is undefined -> no network egress"
deploy_evil cmp '' 'function invoke(i){ try{ return {c:compose("events:post","{}")}; }catch(e){ return {denied:true}; } }'
hasc "$(p "$P1" /v1/sandbox:cmp '')" '"denied":true' "undeclared compose -> refused (allowlist)"

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
