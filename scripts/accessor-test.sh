#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Object policy + property inheritance + accessor-verb dispatch (ADR-0031).
#
# Starts its own host over a durable store and asserts, on BOTH executor backends
# (in-process and process isolation, ADR-0019):
#   (1) object-level policy ($policy) gates GET/PUT/DELETE;
#   (2) declared `inherit` properties resolve up the ancestry — identically via the
#       REST data plane AND via a verb's `object` capability (the worker seeds the
#       inherited value in its snapshot phase under process isolation);
#   (3) bare-object CRUD dispatches to a defined accessor verb (:get/:create), with
#       deploy-time name/kind validation and the accessor's policy overriding the
#       baseline object gate.
# Builds + starts its own host. Run from the repo root: ./scripts/accessor-test.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

OP=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
WC=examples/word-count/target/wasm32-wasip1/release/word_count.wasm
B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 408 a deploy-and-call (restact#342)
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; LOG="${TMPDIR:-/tmp}/restact-accessor.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
# -g (globoff): keep curl from glob-expanding the `{id}` in bound-verb routes.
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }
hdr()  { local d="$1" w="$2"; shift 2; local h; h="$(curl -gs -o /dev/null -D - "$@")"; case "$h" in *"$w"*) ok "$d";; *) bad "$d — wanted header *$w*";; esac; }
# Exact membership in an obj-probe `props=[a,b] children=[..] verbs=[..]` line (a substring
# match would confuse `sec` with `secret`). Both refuse a response with no `props=[` at all,
# so a failed call can never pass vacuously.
prop_list() { printf '%s' "$1" | sed -n 's/.*props=\[\([^]]*\)\].*/\1/p'; }
has_prop()   { local d="$1" w="$2"; shift 2; local g l; g="$(curl -gs "$@")"; case "$g" in *"props=["*) ;; *) bad "$d — no shape in '$g'"; return;; esac; l="$(prop_list "$g")"; case ",$l," in *",$w,"*) ok "$d";; *) bad "$d — '$w' not in props [$l]";; esac; }
lacks_prop() { local d="$1" w="$2"; shift 2; local g l; g="$(curl -gs "$@")"; case "$g" in *"props=["*) ;; *) bad "$d — no shape in '$g'"; return;; esac; l="$(prop_list "$g")"; case ",$l," in *",$w,"*) bad "$d — '$w' unexpectedly in props [$l]";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; }
trap cleanup EXIT

# start_host [extra KEY=VAL env...] — fresh durable data dir per start.
start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-accessor.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

# suite <backend-label> — the full ADR-0031 matrix, parameterized only by the label.
suite() {
  local m="$1"

  say "[$m] Object-level policy (\$policy gates CRUD)"
  code "[$m] PUT priv/1 data -> 204"            204 -X PUT -H "$JA" -d '{"x":"1"}' "$B/v1/priv/1"
  body "[$m] GET priv/1 public-read shows x"    '"x"' -X GET "$B/v1/priv/1"
  code "[$m] set \$policy read=nobody -> 204"   204 -X PUT -H "$JA" -d '{"$policy":{"read":["sub:nobody"]}}' "$B/v1/priv/1"
  code "[$m] GET priv/1 read-denied -> 404"     404 -X GET "$B/v1/priv/1"
  nbody "[$m] read-denied object hidden from GET /v1" 'priv/1' -X GET "$B/v1"
  code "[$m] reopen \$policy read=public -> 204" 204 -X PUT -H "$JA" -d '{"$policy":{"read":["public"]}}' "$B/v1/priv/1"
  nbody "[$m] \$policy never in representation"  '$policy' -X GET "$B/v1/priv/1"
  code "[$m] malformed \$policy -> 400"         400 -X PUT -H "$JA" -d '{"$policy":{"read":["nope:x"]}}' "$B/v1/priv/1"
  code "[$m] PUT wg/1 -> 204"                   204 -X PUT -H "$JA" -d '{"a":"1"}' "$B/v1/wg/1"
  code "[$m] lock write=nobody -> 204"          204 -X PUT -H "$JA" -d '{"$policy":{"write":["sub:nobody"]}}' "$B/v1/wg/1"
  code "[$m] undeclared write now 403"          403 -X PUT -H "$JA" -d '{"b":"2"}' "$B/v1/wg/1"
  code "[$m] PUT dg/1 -> 204"                   204 -X PUT -H "$JA" -d '{"a":"1"}' "$B/v1/dg/1"
  code "[$m] lock delete=nobody -> 204"         204 -X PUT -H "$JA" -d '{"$policy":{"delete":["sub:nobody"]}}' "$B/v1/dg/1"
  code "[$m] DELETE dg/1 denied -> 403"         403 -X DELETE "$B/v1/dg/1"

  say "[$m] Object policy read-back (?meta=policy, feature object-policy-read)"
  # Anonymous owns the objects it creates, so it is the manager and may read the
  # policy; the read renders the EFFECTIVE policy (defaults filled) + $owner.
  code "[$m] PUT pol/1 -> 204"                   204 -X PUT -H "$JA" -d '{"a":"1"}' "$B/v1/pol/1"
  body "[$m] owner reads default policy"         '"write":["owner"]' -X GET "$B/v1/pol/1?meta=policy"
  body "[$m] policy read echoes \$owner"         '"owner":"anonymous"' -X GET "$B/v1/pol/1?meta=policy"
  body "[$m] policy read NOT in representation: facet only" '"delete"' -X GET "$B/v1/pol/1?meta=policy"
  code "[$m] set \$policy w/ delegate -> 204"    204 -X PUT -H "$JA" -d '{"$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}}' "$B/v1/pol/1"
  body "[$m] policy read-back round-trips delegate" 'sub:bob' -X GET "$B/v1/pol/1?meta=policy"
  nbody "[$m] plain GET still omits \$policy"    '$policy' -X GET "$B/v1/pol/1"
  code "[$m] unknown ?meta facet -> 400"         400 -X GET "$B/v1/pol/1?meta=bogus"
  code "[$m] ?meta=policy on missing obj -> 404" 404 -X GET "$B/v1/pol/absent?meta=policy"
  code "[$m] lock write=nobody -> 204"           204 -X PUT -H "$JA" -d '{"$policy":{"write":["sub:nobody"]}}' "$B/v1/pol/1"
  code "[$m] non-manager policy read -> 404"     404 -X GET "$B/v1/pol/1?meta=policy"
  body "[$m] but public read of body still works" '"a"' -X GET "$B/v1/pol/1"

  say "[$m] Raw \$policy read (?meta=policy&raw=1, ADR-0034)"
  code "[$m] PUT raw/1 (read-only \$policy) -> 204" 204 -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["public"]}}' "$B/v1/raw/1"
  body "[$m] effective fills write default"       '"write":["owner"]' -X GET "$B/v1/raw/1?meta=policy"
  body "[$m] raw shows write unset (empty)"       '"write":[]' -X GET "$B/v1/raw/1?meta=policy&raw=1"

  say "[$m] Ownership is fixed (\$owner may only restate the owner, ADR-0111)"
  # write=public keeps anonymous a MANAGER (so it can still read the policy). Nobody,
  # the owner included, can change who owns the object; restating the owner is a no-op.
  code "[$m] PUT own/1 (write=public) -> 204"    204 -X PUT -H "$JA" -d '{"a":"1","$policy":{"write":["public"]}}' "$B/v1/own/1"
  code "[$m] owner gives \$owner -> bob 403"      403 -X PUT -H "$JA" -d '{"$owner":"bob"}' "$B/v1/own/1"
  body "[$m] owner is still anonymous"            '"owner":"anonymous"' -X GET "$B/v1/own/1?meta=policy"
  code "[$m] owner restating \$owner -> 204"      204 -X PUT -H "$JA" -d '{"$owner":"anonymous"}' "$B/v1/own/1"
  code "[$m] empty \$owner -> 400"                400 -X PUT -H "$JA" -d '{"$owner":""}' "$B/v1/own/1"

  say "[$m] Property value inheritance (REST and via a verb)"
  code "[$m] deploy cfg:init (action)"          201 -X POST --data-binary @"$OP" "$B/v1/modules?verb=cfg:init&kind=action&$WALL"
  code "[$m] declare inherit props on cfg"      204 -X PUT -H "$JA" -d '[{"name":"theme","inherit":true,"default":"D"},{"name":"lang","inherit":true,"default":"en"}]' "$B/v1/cfg:init/props"
  body "[$m] verb sets theme on cfg -> ok"      "ok"   -X POST --data-binary 'set theme blue' "$B/v1/cfg:init"
  # A never-created instance is ABSENT even though `theme`/`lang` would inherit:
  # existence == own stored data; inheritance only ENRICHES an existing object
  # (ADR-0031), consistent with GET /v1. (The verb snapshot below differs — a verb
  # invoked on a path is a deliberate act, not a data-plane existence probe.)
  code "[$m] phantom cfg/1 (no data) -> 404"    404 -X GET "$B/v1/cfg/1"
  code "[$m] PUT cfg/1 local data -> 204"       204 -X PUT -H "$JA" -d '{"own":"x"}' "$B/v1/cfg/1"
  body "[$m] REST: existing cfg/1 inherits theme" 'blue' -X GET "$B/v1/cfg/1"
  body "[$m] REST: existing cfg/1 default lang" 'en'   -X GET "$B/v1/cfg/1"
  code "[$m] PUT cfg/2 local theme=red -> 204"  204 -X PUT -H "$JA" -d '{"theme":"red"}' "$B/v1/cfg/2"
  body "[$m] REST: local override wins (cfg/2)" 'red'  -X GET "$B/v1/cfg/2"
  # Via a verb's object capability: the inherited value is seeded in the snapshot —
  # under process isolation this happens in the worker, proving backend parity.
  code "[$m] deploy cfg/{id}:probe (action)"    201 -X POST --data-binary @"$OP" "$B/v1/modules?verb=cfg/{id}:probe&kind=action&$WALL"
  code "[$m] declare theme inherit on probe"    204 -X PUT -H "$JA" -d '[{"name":"theme","inherit":true,"default":"D"}]' "$B/v1/cfg/{id}:probe/props"
  body "[$m] VERB: object.get inherits theme"   'blue' -X POST --data-binary 'get theme' "$B/v1/cfg/5:probe"
  body "[$m] VERB: local instance wins"         'red'  -X POST --data-binary 'get theme' "$B/v1/cfg/2:probe"
  code "[$m] inherit on shared scope -> 400"    400 -X PUT -H "$JA" -d '[{"name":"g","scope":"shared","inherit":true}]' "$B/v1/cfg:init/props"

  # ADR-0033: object capability shape (properties+children+verbs) + cross-object
  # set-at on BOTH backends — under process isolation these run in the worker,
  # proving backend parity for the new capability methods.
  code "[$m] seed child cfg/5/sub"              204 -X PUT -H "$JA" -d '{"v":"1"}' "$B/v1/cfg/5/sub"
  body "[$m] VERB: shape lists a child"         'cfg/5/sub' -X POST --data-binary 'shape' "$B/v1/cfg/5:probe"
  body "[$m] VERB: shape lists a verb"          'probe'     -X POST --data-binary 'shape' "$B/v1/cfg/5:probe"
  code "[$m] VERB: set-at foreign object 200"   200 -X POST --data-binary 'setat cfgtgt note hi' "$B/v1/cfg/5:probe"
  body "[$m] foreign object got set-at value"   'hi' -X GET "$B/v1/cfgtgt"

  say "[$m] Accessor-verb dispatch (on by default)"
  code "[$m] GET acc/1 no accessor/no data 404" 404 -X GET "$B/v1/acc/1"
  code "[$m] POST acc/1 no create accessor 405" 405 -X POST -d 'x' "$B/v1/acc/1"
  code "[$m] deploy acc/{id}:get (function)"    201 -X POST --data-binary @"$WC" "$B/v1/modules?verb=acc/{id}:get&kind=function&$WALL"
  body "[$m] GET acc/1 dispatches to :get"      '3' -X GET "$B/v1/acc/1?input=a%20b%20c"
  code "[$m] deploy acc/{id}:create (action)"   201 -X POST --data-binary @"$OP" "$B/v1/modules?verb=acc/{id}:create&kind=action&$WALL"
  body "[$m] POST acc/1 dispatches to :create"  'ok' -X POST --data-binary 'set k v' "$B/v1/acc/1"
  hdr  "[$m] OPTIONS acc/1 Allow has POST"      'POST' -X OPTIONS "$B/v1/acc/1"
  # :list (collection enumeration) on GET, :set (partial/property write) on PATCH,
  # and PATCH's back-compat fall-through to :update (ADR-0037).
  code "[$m] deploy lst/{id}:list (function)"   201 -X POST --data-binary @"$WC" "$B/v1/modules?verb=lst/{id}:list&kind=function&$WALL"
  body "[$m] GET lst/1 dispatches to :list"     '3' -X GET "$B/v1/lst/1?input=a%20b%20c"
  code "[$m] deploy st/{id}:set (action)"       201 -X POST --data-binary @"$OP" "$B/v1/modules?verb=st/{id}:set&kind=action&$WALL"
  body "[$m] PATCH st/1 dispatches to :set"     'ok' -X PATCH --data-binary 'set k v' "$B/v1/st/1"
  hdr  "[$m] OPTIONS st/1 Allow has PATCH"      'PATCH' -X OPTIONS "$B/v1/st/1"
  code "[$m] deploy up/{id}:update (action)"    201 -X POST --data-binary @"$OP" "$B/v1/modules?verb=up/{id}:update&kind=action&$WALL"
  body "[$m] PATCH up/1 falls back to :update"  'ok' -X PATCH --data-binary 'set k v' "$B/v1/up/1"
  code "[$m] deploy x:list as action -> 400"    400 -X POST --data-binary @"$OP" "$B/v1/modules?verb=x:list&kind=action&$WALL"
  code "[$m] deploy x:set as function -> 400"   400 -X POST --data-binary @"$WC" "$B/v1/modules?verb=x:set&kind=function&$WALL"
  code "[$m] deploy x:get as action -> 400"     400 -X POST --data-binary @"$OP" "$B/v1/modules?verb=x:get&kind=action&$WALL"
  code "[$m] deploy x:create as function -> 400" 400 -X POST --data-binary @"$WC" "$B/v1/modules?verb=x:create&kind=function&$WALL"
  # The accessor's execute policy OVERRIDES the baseline object read gate.
  code "[$m] PUT ovr/1 -> 204"                  204 -X PUT -H "$JA" -d '{"x":"1"}' "$B/v1/ovr/1"
  code "[$m] ovr/1 \$policy read=nobody -> 204" 204 -X PUT -H "$JA" -d '{"$policy":{"read":["sub:nobody"]}}' "$B/v1/ovr/1"
  code "[$m] GET ovr/1 stored read gated 404"   404 -X GET "$B/v1/ovr/1"
  code "[$m] deploy ovr/{id}:get (function)"    201 -X POST --data-binary @"$WC" "$B/v1/modules?verb=ovr/{id}:get&kind=function&$WALL"
  body "[$m] GET ovr/1 accessor overrides gate" '2' -X GET "$B/v1/ovr/1?input=a%20b"

  say "[$m] Discovery advertises the features"
  body "[$m] object-policy"        '"object-policy"' -X GET "$B/.well-known/restact"
  body "[$m] property-inheritance" '"property-inheritance"' -X GET "$B/.well-known/restact"
  body "[$m] bare-path-accessor"   '"bare-path-accessor-dispatch"' -X GET "$B/.well-known/restact"
  body "[$m] set-list-accessors"   '"set-list-accessors"' -X GET "$B/.well-known/restact"
  body "[$m] accessorDispatch flag" '"accessorDispatch":true' -X GET "$B/.well-known/restact"
}

say "Build host + guests"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
( cd examples/obj-probe && cargo component build --release >/dev/null 2>&1 ) || { echo "obj-probe build failed"; exit 2; }
( cd examples/word-count && cargo component build --release >/dev/null 2>&1 ) || { echo "word-count build failed"; exit 2; }

say "Backend: in-process"
start_host && suite "in-process"

say "Backend: process isolation (ADR-0019)"
start_host RESTACT_ISOLATION=process && suite "process"


# suite_inherit_auth <label> — restact#407 (ADR-0112 amendment): an inherited value is gated
# at the HOLDING ancestor, never at the child, under HS256 auth. RESTACT_OBJECT_BINDING=implicit
# is deliberate (as conformance-test.sh): it lets bob define a verb on his own child.
SECRET="accessor-inherit-secret-$$-padding-to-32-bytes"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ));
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }

suite_inherit_auth() {
  local m="$1"
  local A=(-H "Authorization: Bearer $(mint alice)")
  local BOB=(-H "Authorization: Bearer $(mint bob)")
  local PROPS='[{"name":"sec","inherit":true,"acl":{"read":["owner"],"write":["owner"]}},{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}},{"name":"pv","inherit":true,"acl":{"read":["prop:reader"],"write":["owner"]}}]'

  say "[$m] Inherited values are gated at the holder (restact#407)"
  code "[$m] alice PUT ih (the holder)"            204 "${A[@]}" -X PUT -H "$JA" -d '{"note":"root"}' "$B/v1/ih"
  code "[$m] alice deploys ih:decl"                201 "${A[@]}" -X POST --data-binary @"$OP" "$B/v1/modules?verb=ih:decl&kind=action&exec=public&$WALL"
  code "[$m] alice declares the three members"     204 "${A[@]}" -X PUT -H "$JA" -d "$PROPS" "$B/v1/ih:decl/props"
  code "[$m] alice stores the holder values"       204 "${A[@]}" -X PUT -H "$JA" -d '{"sec":"S3CRET","pub":"OPEN","reader":"alice","pv":"PVSECRET"}' "$B/v1/ih"
  code "[$m] alice deploys ih/{id}:probe"          201 "${A[@]}" -X POST --data-binary @"$OP" "$B/v1/modules?verb=ih/{id}:probe&kind=action&exec=public&$WALL"
  code "[$m] alice declares the probe's members"   204 "${A[@]}" -X PUT -H "$JA" -d "$PROPS" "$B/v1/ih/{id}:probe/props"

  # A bound get on an absent child: bob is only its pending creator.
  nbody "[$m] bob: bound get sec on ih/7 hides the holder's value" 'S3CRET' "${BOB[@]}" -X POST --data 'get sec' "$B/v1/ih/7:probe"
  body  "[$m] bob: bound get pub on ih/7 (vacuity)"      'OPEN'   "${BOB[@]}" -X POST --data 'get pub' "$B/v1/ih/7:probe"
  body  "[$m] alice: bound get sec on ih/7"              'S3CRET' "${A[@]}"   -X POST --data 'get sec' "$B/v1/ih/7:probe"

  # A child bob owns: the data plane and get-at/shape-at must not unlock the holder either.
  code  "[$m] bob PUT ih/8 (his own child)"              204 "${BOB[@]}" -X PUT -H "$JA" -d '{"x":"1","reader":"bob"}' "$B/v1/ih/8"
  nbody "[$m] bob GET ih/8 hides sec"                    'S3CRET'   "${BOB[@]}" "$B/v1/ih/8"
  nbody "[$m] bob GET ih/8 hides pv (prop:reader names alice on ih)" 'PVSECRET' "${BOB[@]}" "$B/v1/ih/8"
  body  "[$m] bob GET ih/8 shows pub (vacuity)"          'OPEN'     "${BOB[@]}" "$B/v1/ih/8"
  body  "[$m] alice GET ih/8 shows sec (bounded by her read of ih)" 'S3CRET' "${A[@]}" "$B/v1/ih/8"
  nbody "[$m] bob: getat ih/8 sec"                       'S3CRET' "${BOB[@]}" -X POST --data 'getat ih/8 sec' "$B/v1/ih/7:probe"
  lacks_prop "[$m] bob: shapeat ih/8 omits sec"          sec "${BOB[@]}" -X POST --data 'shapeat ih/8' "$B/v1/ih/7:probe"
  has_prop   "[$m] bob: shapeat ih/8 lists pub (vacuity)" pub "${BOB[@]}" -X POST --data 'shapeat ih/8' "$B/v1/ih/7:probe"

  # An attacker-chosen declaration on bob's own child.
  code  "[$m] bob deploys ih/8:steal"                   201 "${BOB[@]}" -X POST --data-binary @"$OP" "$B/v1/modules?verb=ih/8:steal&kind=action&exec=public&$WALL"
  code  "[$m] bob declares sec read:[public] on ih/8"   204 "${BOB[@]}" -X PUT -H "$JA" -d '[{"name":"sec","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]' "$B/v1/ih/8:steal/props"
  code  "[$m] bob: steal verb call succeeds (vacuity)"  200 "${BOB[@]}" -X POST --data 'get sec' "$B/v1/ih/8:steal"
  nbody "[$m] bob: steal verb's bound get sec"           'S3CRET' "${BOB[@]}" -X POST --data 'get sec' "$B/v1/ih/8:steal"
  nbody "[$m] bob GET ih/8 still hides sec"              'S3CRET' "${BOB[@]}" "$B/v1/ih/8"

  # Write-then-read: a member the verb writes is the child's own.
  body  "[$m] bob: set sec on ih/9"                      'ok'   "${BOB[@]}" -X POST --data 'set sec mine' "$B/v1/ih/9:probe"
  body  "[$m] bob: get sec on ih/9 reads his own value"  'mine' "${BOB[@]}" -X POST --data 'get sec' "$B/v1/ih/9:probe"
}

if command -v openssl >/dev/null 2>&1; then
  say "Inherited values gated at the holder, in-process (HS256)"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit && suite_inherit_auth "in-process+auth"
  say "Inherited values gated at the holder, process isolation (HS256)"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_ISOLATION=process && suite_inherit_auth "process+auth"
else
  echo "skip: inherit-gate legs need openssl to mint JWTs"
fi

# Accessor dispatch can be disabled, falling back to stored data on the same routes.
say "RESTACT_ACCESSOR_DISPATCH=off — CRUD always serves stored data"
start_host RESTACT_ACCESSOR_DISPATCH=off || true
code "[off] deploy nodisp/{id}:get (function)" 201 -X POST --data-binary @"$WC" "$B/v1/modules?verb=nodisp/{id}:get&kind=function&$WALL"
code "[off] PUT nodisp/1 data -> 204"          204 -X PUT -H "$JA" -d '{"z":"9"}' "$B/v1/nodisp/1"
body "[off] GET nodisp/1 serves stored data"   '"z"' -X GET "$B/v1/nodisp/1"
body "[off] discovery accessorDispatch=false"  '"accessorDispatch":false' -X GET "$B/.well-known/restact"
nbody "[off] no bare-path-accessor feature"    'bare-path-accessor-dispatch' -X GET "$B/.well-known/restact"
nbody "[off] no set-list-accessors feature"    'set-list-accessors' -X GET "$B/.well-known/restact"

printf '\n\033[1;34m==>\033[0m Results: \033[32m%d passed\033[0m, \033[31m%d failed\033[0m\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
