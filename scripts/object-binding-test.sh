#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_seed_default; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Object-binding modes (ADR-0030) — server-configurable verb↔object coupling.
#
# For each mode (implicit / strict) this starts its own host over a
# durable store and asserts two things:
#   (1) the deploy-time gate + object DELETE behave per mode, and
#   (2) core functionality (deploy+invoke, data-plane CRUD incl. DELETE, and the
#       bootstrapped docs:renderHTML when built) still works in that mode.
# Then it runs the whole matrix once more under process isolation (ADR-0019) for
# executor-backend parity — the gate + cascade run parent-side, the invoke in a
# worker. Builds + starts its own host; skips renderHTML if the renderer is absent.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
# MIN-16: the active stable toolchain's bin (any host triple), not a hardcoded macOS-arm64 path.
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
OP=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
WC=examples/word-count/target/wasm32-wasip1/release/word_count.wasm
B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init object-binding; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }
hdr()  { local d="$1" w="$2"; shift 2; local h; h="$(curl -gs -o /dev/null -D - "$@")"; case "$h" in *"$w"*) ok "$d";; *) bad "$d — wanted header *$w*";; esac; }

# HS256 minting for the two-principal section (ADR-0079). Skipped wholesale if
# openssl is unavailable — every other section here is single-principal.
SECRET="objbind-secret-$$-padding-to-32-bytes"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}


# code_not2xx <desc> <curl args...> — the request must not succeed (any non-2xx answer).
code_not2xx() { local d="$1"; shift; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; case "$c" in 2??) bad "$d — wanted a refusal, got $c";; *) ok "$d (HTTP $c)";; esac; }
# log_has / log_hasnt <desc> <fixed string> — the host's log (operator log) carries / lacks the text.
log_has()   { if grep -qF -- "$2" "$LOG"; then ok "$1"; else bad "$1 — '$2' missing from the host log ($LOG)"; fi; }
# log_has2 <desc> <frag> <frag> <frag> — ONE log line carries all three fragments.
log_has2()  { if grep -F -- "$2" "$LOG" | grep -F -- "$3" | grep -qF -- "$4"; then ok "$1"; else bad "$1 — no single log line with '$2', '$3' and '$4' ($LOG)"; fi; }
log_hasnt() { if grep -qF -- "$2" "$LOG"; then bad "$1 — '$2' unexpectedly in the host log"; else ok "$1"; fi; }
# need_js <label> — 0 when the JS tier is up; otherwise skip, or fail under RESTACT_REQUIRE_JS=1.
need_js() {
  curl -gs "$B/.well-known/restact" | grep -q 'text/javascript' && return 0
  if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then bad "$1: JS required but the runner is unavailable"; else echo "  (skip) $1: JS runner unavailable"; fi
  return 1
}

# same <desc> <objA> <urlA> <objB> <urlB> <curl args...> — the two requests (differing only in
# the URL) get the same status and body, each with its own object path blanked.
same() {
  local d="$1" oa="$2" ua="$3" ob="$4" ub="$5"; shift 5
  local ga gb
  ga="$(curl -gs -w '\n%{http_code}' "$@" "$ua" | sed "s#$oa#<P>#g")"
  gb="$(curl -gs -w '\n%{http_code}' "$@" "$ub" | sed "s#$ob#<P>#g")"
  [ "$ga" = "$gb" ] && ok "$d" || bad "$d — '$ga' vs '$gb'"
}

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

# start_host <mode> [extra KEY=VAL env...] — fresh data dir per start so the index
# is clean. Returns non-zero (and records a fail) if the host never answers.
start_host() {
  local mode="$1"; shift
  stop_host
  if [ "${KEEP_DATA:-0}" = 1 ] && [ -n "$DATA" ]; then :   # a restart over the same store
  else
    [ -n "$DATA" ] && rm -rf "$DATA"
    DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-objbind.XXXXXX")"
  fi
  local bind_env="RESTACT_OBJECT_BINDING=$mode"
  [ "$mode" = "-" ] && bind_env="RESTACT_OBJECT_BINDING_UNSET=1"   # "-" = leave the binding unset (restact#282)
  env -u RESTACT_OBJECT_BINDING "$bind_env" RESTACT_DATA_DIR="$DATA" "$@" \
      ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "host failed to start (mode=$mode; see $LOG)"; return 1
}

# gate_checks <mode> — the mode-specific deploy-gate + DELETE-cascade assertions.
gate_checks() {
  local m="$1"
  body "[$m] discovery advertises objectBinding=$m" "\"objectBinding\":\"$m\"" -X GET "$B/.well-known/restact"
  # restact#388: the token names a COUPLED mode, so only strict advertises it.
  if [ "$m" = implicit ]; then
    nbody "[$m] discovery omits the object-binding feature" '"object-binding"' -X GET "$B/.well-known/restact"
  else
    body "[$m] discovery advertises object-binding feature" '"object-binding"' -X GET "$B/.well-known/restact"
  fi
  case "$m" in
    implicit)
      code "[$m] deploy on missing object -> 201" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=zzz:yyy&kind=action&$WALL"
      code "[$m] GET zzz -> 404 (nothing materializes it)" 404 -X GET "$B/act/zzz"
      # Implicit DELETE removes data only — a verb on the object survives.
      code "[$m] PUT zzz data -> 201"             201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/zzz"
      code "[$m] DELETE zzz -> 204"               204 -X DELETE "$B/act/zzz"
      code "[$m] GET zzz -> 404 after delete"     404 -X GET "$B/act/zzz"
      code "[$m] verb zzz:yyy survives delete"    200 -X GET "$B/act/zzz:yyy/code"
      ;;
    strict)
      code "[$m] deploy on missing object -> 409" 409 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sss:do&kind=action&$WALL"
      body "[$m] 409 carries object-binding code" "object-binding" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sss:do&kind=action&$WALL"
      code "[$m] create object first -> 201"      201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/sss"
      code "[$m] deploy now succeeds -> 201"      201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sss:do&kind=action&$WALL"
      code "[$m] re-deploy still 201"             201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sss:do&kind=action&$WALL"
      code "[$m] second verb on same object 201"  201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sss:two&kind=action&$WALL"
      code "[$m] unbound verb is exempt -> 201"   201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=:bulk&kind=action&$WALL"
      ;;
  esac
}

# refuse_cascade_checks <mode> — a DELETE with `?_cascade=refuse` removes no verb: refused while one is bound
# under strict, and the object goes alone under implicit. On a verb property it is refused (ADR-0219).
refuse_cascade_checks() {
  local m="$1" u="$B/act/rcobj"
  body "[$m] discovery advertises delete-refuse-cascade" '"delete-refuse-cascade"' -X GET "$B/.well-known/restact"
  code "[$m] create rcobj" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$u"
  code "[$m] deploy rcobj:do" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=rcobj:do&kind=action&$WALL"
  code "[$m] DELETE of the verb's code with _cascade=refuse -> 400" 400 -X DELETE "$u:do/code?_cascade=refuse"
  body "[$m] ... naming the parameter" '"parameter":"_cascade"' -X DELETE "$u:do/code?%5Fcascade=refuse"
  code "[$m] PUT policy with _cascade=refuse -> 400" 400 -X PUT -H "$JA" -d '{"execute":["owner"]}' "$u:do/policy?_cascade=refuse"
  code "[$m] DELETE of the verb's code with an unknown parameter -> 400" 400 -X DELETE "$u:do/code?zz=1"
  body "[$m] ... naming it" '"parameter":"zz"' -X DELETE "$u:do/code?zz=1"
  code "[$m] GET meta with an unknown parameter -> 400" 400 "$u:do/meta?zz=1"
  code "[$m] the verb stays after them" 200 "$u:do/code"
  if [ "$m" = strict ]; then
    code  "[$m] DELETE refusing the cascade -> 409" 409 -X DELETE "$u?_cascade=refuse"
    body  "[$m] ... listing the verb" '"restact_blocking_verbs":["rcobj:do"]' -X DELETE "$u?_cascade=refuse"
    nbody "[$m] ... not as an elevated verb" 'as its owner' -X DELETE "$u?_cascade=refuse"
    code  "[$m] the object stays" 200 "$u"
    code  "[$m] the verb stays" 200 "$u:do/code"
    code  "[$m] delete the verb" 204 -X DELETE "$u:do/code"
    code  "[$m] then the refusing DELETE succeeds" 204 -X DELETE "$u?_cascade=refuse"
  else
    code "[$m] DELETE refusing the cascade -> 204" 204 -X DELETE "$u?_cascade=refuse"
    code "[$m] the verb stays" 200 "$u:do/code"
  fi
  code "[$m] the object is gone" 404 "$u"
}

# core_smoke <mode> — mode-agnostic "the rest still works" checks. Pre-creates the
# verb's backing object so the deploy also passes under strict.
core_smoke() {
  local m="$1"
  code "[$m] create backing object"     201 -X PUT -H "$JA" -d '{"seed":"1"}' "$B/act/core"
  code "[$m] deploy core:echo (action)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=core:echo&kind=action&$WALL"
  body "[$m] invoke core:echo"          "hi" -X POST --data-binary 'echo hi' "$B/act/core:echo"
  code "[$m] data-plane PUT -> 201"     201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/cobj"
  body "[$m] data-plane GET"            '"k"' -X GET "$B/act/cobj"
  code "[$m] data-plane DELETE -> 204"  204 -X DELETE "$B/act/cobj"
  code "[$m] GET deleted -> 404"        404 -X GET "$B/act/cobj"
  if curl -gs "$B/.well-known/restact" | grep -q 'docs:renderHTML'; then
    hdr  "[$m] renderHTML is text/html" "text/html" -X GET "$B/act/docs/README:renderHTML"
    body "[$m] renderHTML produces h1"  "<h1" -X GET "$B/act/docs/README:renderHTML"
  else
    echo "  (skip) [$m] docs:renderHTML not bootstrapped (renderer/docs unavailable)"
  fi
}

# fresh_key_gate <label> [extra KEY=VAL env...] — ADR-0079. Everything above is
# single-principal, where the ownership half of the coupled gate is invisible
# (one caller owns everything). This section starts a `strict` host WITH HS256
# auth and drives it as TWO principals, because the question it answers only
# exists there: may an authenticated caller define a verb at a FRESH exact key
# under ANOTHER principal's object path? ADR-0060 D1 gates replacement only, so
# the coupled object-binding gate is the whole answer — including for
# wildcard-rooted engine verbs, which resolve to their deepest CONCRETE ancestor.
fresh_key_gate() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] fresh-key gate needs openssl to mint JWTs"; return 0; }
  start_host strict RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  local ALICE BOB AH BH
  ALICE="$(mint alice)"; BOB="$(mint bob)"
  AH="Authorization: Bearer $ALICE"; BH="Authorization: Bearer $BOB"

  # --- a concrete route: gated on the object it binds to --------------------
  # others read it, so a refusal about it is a 403 and not the hidden 409
  local SHARED='{"t":"a","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}'
  code "[$L] alice creates+owns hq/one"          201 -H "$AH" -X PUT -H "$JA" -d "$SHARED" "$B/act/hq/one"
  code "[$L] bob fresh key on alice's object -> 403" 403 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hq/one:evil&kind=action&$WALL"
  body "[$L] 403 carries forbidden code"         '"restact_code":"forbidden"' -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hq/one:evil&kind=action&$WALL"
  code "[$L] bob squats an absent deeper object -> 409" 409 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hq/one/pages/p1:evil&kind=action&$WALL"
  code "[$L] nothing was registered -> 404"      404 -X GET "$B/act/hq/one:evil/code"
  code "[$L] alice (owner) may define -> 201"    201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hq/one:ok&kind=action&$WALL"

  # --- wildcard-rooted engine verbs: gated on the CONCRETE ancestor ---------
  code "[$L] wildcard before its root exists -> 409" 409 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=ws/{id}:pageView&kind=action&$WALL"
  code "[$L] alice creates+owns the root ws"     201 -H "$AH" -X PUT -H "$JA" -d '{"kind":"root","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/ws"
  code "[$L] root owner deploys ws/{id}:pageView -> 201" 201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=ws/{id}:pageView&kind=action&exec=public&$WALL"
  code "[$L] bob's wildcard on the same root -> 403" 403 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=ws/{id}:evilView&kind=action&$WALL"
  code "[$L] bob's DEEP wildcard, same ancestor -> 403" 403 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=ws/{id}/pages/{id}/blocks/{id}:evilCell&kind=action&$WALL"
  code "[$L] LEADING wildcard is root scope, operator-only -> 403" 403 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb={id}:evil&kind=action&$WALL"

  # --- the mechanism stays usable ------------------------------------------
  code "[$L] bob creates his own workspace"      201 -H "$BH" -X PUT -H "$JA" -d '{"t":"b"}' "$B/act/ws/bobws"
  body "[$L] the engine verb resolves on it"     "hi" -H "$BH" -X POST --data-binary 'echo hi' "$B/act/ws/bobws:pageView"
  code "[$L] bob may extend his OWN object -> 201" 201 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=ws/bobws:mine&kind=action&$WALL"

  # --- an object the caller may not read is answered as an absent one -------
  local OWN='{"t":"a","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}'
  local PUBP='{"t":"a","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}'
  local UP="wall_ms=30000"
  code "[$L] alice creates hq/priv (owner-only)"  201 -H "$AH" -X PUT -H "$JA" -d "$OWN" "$B/act/hq/priv"
  code "[$L] alice deploys hq/priv:a"             201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hq/priv:a&kind=action&$UP"
  code "[$L] alice creates hq/pub (public read)"  201 -H "$AH" -X PUT -H "$JA" -d "$PUBP" "$B/act/hq/pub"
  code "[$L] alice deploys hq/pub:a"              201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hq/pub:a&kind=action&$UP"
  code "[$L] bob cannot read hq/priv -> 404"      404 -H "$BH" -X GET "$B/act/hq/priv"
  code "[$L] bob's upload onto hidden hq/priv -> 409" 409 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hq/priv:x&kind=action&$UP"
  body "[$L] ... carries the object-binding code" '"restact_code":"object-binding"' -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hq/priv:x&kind=action&$UP"
  same "[$L] hidden upload equals the absent-object upload" hq/priv "$B/act/modules?verb=hq/priv:x&kind=action&$UP" hq/nope "$B/act/modules?verb=hq/nope:x&kind=action&$UP" -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO"
  code "[$L] nothing was registered -> 404"       404 -X GET "$B/act/hq/priv:x/code"
  code "[$L] alice still owns hq/priv, data intact" 200 -H "$AH" -X GET "$B/act/hq/priv"
  code "[$L] a reader keeps the 403 (hq/pub:x)"   403 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hq/pub:x&kind=action&$UP"
  # the verb-property plane: the absent baseline is a child of hq/pub that does not exist
  # (the collection verb hq/pub:a resolves there by inheritance, so the gate decides).
  same "[$L] hidden PUT :code equals the absent-object answer" hq/priv "$B/act/hq/priv:a/code" hq/pub/zz "$B/act/hq/pub/zz:a/code" -H "$BH" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO"
  same "[$L] hidden PUT :policy equals the absent-object answer" hq/priv "$B/act/hq/priv:a/policy" hq/pub/zz "$B/act/hq/pub/zz:a/policy" -H "$BH" -X PUT -H "$JA" -d '{"execute":["public"]}'
  same "[$L] hidden DELETE :code equals the absent-object answer" hq/priv "$B/act/hq/priv:a/code" hq/pub/zz "$B/act/hq/pub/zz:a/code" -H "$BH" -X DELETE
  # the verb that is already there: its own write rule does not answer a caller who may not read the object
  same "[$L] hidden redeploy equals the absent-object upload" hq/priv "$B/act/modules?verb=hq/priv:a&kind=action&$UP" hq/nope "$B/act/modules?verb=hq/nope:a&kind=action&$UP" -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO"
  code "[$L] hidden redeploy is 409" 409 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hq/priv:a&kind=action&$UP"
  code "[$L] a reader's redeploy keeps the 403" 403 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hq/pub:a&kind=action&$UP"
  same "[$L] an anonymous redeploy tells nothing either" hq/priv "$B/act/modules?verb=hq/priv:a&kind=action&$UP" hq/nope "$B/act/modules?verb=hq/nope:a&kind=action&$UP" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO"
  local RB="{\"sha256\":\"$(printf '0%.0s' $(seq 1 64))\"}"
  same "[$L] hidden rollback equals the absent-object answer" hq/priv "$B/act/hq/priv:a/rollback" hq/pub/zz "$B/act/hq/pub/zz:a/rollback" -H "$BH" -X POST -H "$JA" -d "$RB"
  code "[$L] hidden rollback is 409" 409 -H "$BH" -X POST -H "$JA" -d "$RB" "$B/act/hq/priv:a/rollback"
  code "[$L] a reader's rollback keeps the 403" 403 -H "$BH" -X POST -H "$JA" -d "$RB" "$B/act/hq/pub:a/rollback"
  code "[$L] hidden PUT :code is 409" 409 -H "$BH" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/hq/priv:a/code"
  code "[$L] a reader's PUT :code keeps the 403" 403 -H "$BH" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/hq/pub:a/code"
  code "[$L] hq/priv:a is unchanged (alice reads it)" 200 -H "$AH" -X GET "$B/act/hq/priv:a/code"
  stop_host
}

# cascade_manage_gate <label> [extra KEY=VAL env...] — the object-DELETE cascade needs `manage` (owner-only) on
# each bound verb, the same authority as `DELETE :verb/code` (ADR-0030, ADR-0060 D3). bob may delete the
# object (its $policy lets him) and holds only `write` on alice's verb, so the cascade must refuse him.
cascade_manage_gate() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] cascade-manage gate needs openssl to mint JWTs"; return 0; }
  start_host strict RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  local AH BH OBJ='{"t":"a","$policy":{"read":["public"],"write":["owner"],"delete":["owner","sub:bob"]}}'
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  code "[$L] alice creates cm/obj (bob may delete it)" 201 -H "$AH" -X PUT -H "$JA" -d "$OBJ" "$B/act/cm/obj"
  code "[$L] alice deploys cm/obj:v"                   201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=cm/obj:v&kind=action&$WALL"
  code "[$L] alice grants bob write on cm/obj:v"       204 -H "$AH" -X PUT -H "$JA" -d '{"write":["owner","sub:bob"]}' "$B/act/cm/obj:v/policy"
  body "[$L] the grant landed (policy lists bob)"      'bob' -H "$AH" -X GET "$B/act/cm/obj:v/policy"
  code "[$L] bob's DELETE :code is refused (manage is owner-only)" 403 -H "$BH" -X DELETE "$B/act/cm/obj:v/code"
  code "[$L] bob's cascade DELETE of the object is refused" 403 -H "$BH" -X DELETE "$B/act/cm/obj"
  code "[$L] the verb is still served after the refusal" 200 -H "$AH" -X GET "$B/act/cm/obj:v/code"
  code "[$L] the object is still there after the refusal" 200 -H "$AH" -X GET "$B/act/cm/obj"
  code "[$L] alice's DELETE cascades"                  204 -H "$AH" -X DELETE "$B/act/cm/obj"
  code "[$L] the verb is gone after alice's cascade"   404 -H "$AH" -X GET "$B/act/cm/obj:v/code"
  stop_host
}

# elevated_delete_gate <label> [extra KEY=VAL env...] — a cascade never takes a verb that runs as its owner or
# has the invoker grant (ADR-0217): 409 listing them, nothing removed. The cascade also needs the authority
# a direct `DELETE :verb/code` needs, and its refusal names no verb the caller cannot discover.
elevated_delete_gate() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] needs openssl to mint JWTs"; return 0; }
  start_host strict RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 "$@" || return 0
  local AH BH etag r st
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  local M="$B/act/modules?kind=action&$WALL&verb="
  dep() { code "$1" 201 -H "$2" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$M$3"; }
  local LIST='"restact_blocking_verbs":["ed/obj/{id}:archive","ed/obj:purge"]'
  code "[$L] alice creates ed/obj" 201 -H "$AH" -X PUT -H "$JA" -d '{"t":"a"}' "$B/act/ed/obj"
  dep "[$L] deploy ed/obj:purge runs_as=owner" "$AH" 'ed/obj:purge&runs_as=owner'
  dep "[$L] deploy the ed/obj/{id}:archive invoker verb" "$AH" 'ed/obj/{id}:archive&invoker=1'
  dep "[$L] deploy the ordinary ed/obj:count" "$AH" 'ed/obj:count'
  etag="$(curl -gs -o /dev/null -D - -H "$AH" "$B/act/ed/obj" | tr -d '\r' | grep -i '^etag:')"
  r="$(curl -gs -w '\n%{http_code}' -H "$AH" -X DELETE "$B/act/ed/obj")"; st="${r##*$'\n'}"
  [ "$st" = 409 ] && ok "[$L] DELETE ed/obj is refused 409" || bad "[$L] DELETE ed/obj — wanted 409, got $st"
  case "$r" in *'"restact_code":"object-binding"'*) ok "[$L] ... object-binding";; *) bad "[$L] no object-binding code: $r";; esac
  case "$r" in *"$LIST"*) ok "[$L] ... listing the two elevated verbs, sorted";; *) bad "[$L] wrong list: $r";; esac
  case "$r" in *'ed/obj:count'*) bad "[$L] the ordinary verb is listed: $r";; *) ok "[$L] ... not the ordinary one";; esac
  body "[$L] the object is unchanged" "$etag" -o /dev/null -D - -H "$AH" -X GET "$B/act/ed/obj"
  code "[$L] the elevated verb stands" 200 -H "$AH" -X GET "$B/act/ed/obj:purge/code"
  code "[$L] the ordinary verb stands" 200 -H "$AH" -X GET "$B/act/ed/obj:count/code"
  code "[$L] a stale If-Match is decided first" 412 -H "$AH" -H 'If-Match: "stale"' -X DELETE "$B/act/ed/obj"
  code "[$L] teardown: delete the pattern verb" 204 -H "$AH" -X DELETE "$B/act/ed/obj/%7Bid%7D:archive/code"
  code "[$L] teardown: delete ed/obj:purge" 204 -H "$AH" -X DELETE "$B/act/ed/obj:purge/code"
  code "[$L] then the object deletes" 204 -H "$AH" -X DELETE "$B/act/ed/obj"
  code "[$L] ... taking the ordinary verb" 404 -H "$AH" -X GET "$B/act/ed/obj:count/code"

  # The anchor rule answers only once no elevated verb is left.
  local AN='{"t":"a","$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}'
  code "[$L] alice creates the anchor ed/an" 201 -H "$AH" -X PUT -H "$JA" -d "$AN" "$B/act/ed/an"
  code "[$L] alice creates ed/an/kid" 201 -H "$AH" -X PUT -H "$JA" -d '{"t":"a"}' "$B/act/ed/an/kid"
  dep "[$L] deploy ed/an:purge runs_as=owner" "$AH" 'ed/an:purge&runs_as=owner'
  body "[$L] object-binding comes before governing-anchor" '"restact_code":"object-binding"' -H "$AH" -X DELETE "$B/act/ed/an"
  code "[$L] delete ed/an:purge" 204 -H "$AH" -X DELETE "$B/act/ed/an:purge/code"
  body "[$L] then governing-anchor" '"restact_code":"governing-anchor"' -H "$AH" -X DELETE "$B/act/ed/an"

  # An owner the object's write list leaves out may not remove a verb directly, so not by cascade either.
  code "[$L] alice creates ed/closed" 201 -H "$AH" -X PUT -H "$JA" -d '{"t":"a"}' "$B/act/ed/closed"
  dep "[$L] deploy ed/closed:v" "$AH" 'ed/closed:v'
  code "[$L] alice narrows write to role:editor" 204 -H "$AH" -X PUT -H "$JA" -d '{"$policy":{"read":["public"],"write":["role:editor"],"delete":["owner"]}}' "$B/act/ed/closed"
  code "[$L] premise: the direct verb delete is 403" 403 -H "$AH" -X DELETE "$B/act/ed/closed:v/code"
  code "[$L] the cascade is 403 too" 403 -H "$AH" -X DELETE "$B/act/ed/closed"
  code "[$L] the verb survives" 200 -H "$AH" -X GET "$B/act/ed/closed:v/code"

  # Another principal's verbs on alice's object, bound while the host was implicit.
  code "[$L] alice creates ed/shared" 201 -H "$AH" -X PUT -H "$JA" -d '{"t":"a"}' "$B/act/ed/shared"
  KEEP_DATA=1 start_host implicit RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  dep "[$L] bob binds ed/shared:ahidden" "$BH" 'ed/shared:ahidden&runs_as=owner'
  code "[$L] ... and hides it" 204 -H "$BH" -X PUT -H "$JA" -d '{"read":["owner"],"execute":["owner"]}' "$B/act/ed/shared:ahidden/policy"
  dep "[$L] bob binds ed/shared:zshown" "$BH" 'ed/shared:zshown'
  code "[$L] ... and lets others run it" 204 -H "$BH" -X PUT -H "$JA" -d '{"read":["owner"],"execute":["public"]}' "$B/act/ed/shared:zshown/policy"
  KEEP_DATA=1 start_host strict RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  body "[$L] premise: alice's discovery lists the shown verb" '"ed/shared:zshown"' -H "$AH" -X GET "$B/.well-known/restact"
  nbody "[$L] premise: alice's discovery omits the hidden verb" 'ed/shared:ahidden' -H "$AH" -X GET "$B/.well-known/restact"
  r="$(curl -gs -w '\n%{http_code}' -H "$AH" -X DELETE "$B/act/ed/shared")"; st="${r##*$'\n'}"
  [ "$st" = 403 ] && ok "[$L] another's verbs refuse 403, before the elevated rule" || bad "[$L] wanted 403, got $st"
  case "$r" in *ahidden*) bad "[$L] the hidden verb is named: $r";; *) ok "[$L] the hidden verb is not named";; esac
  case "$r" in *'ed/shared:zshown'*) ok "[$L] the discoverable one is named";; *) bad "[$L] no discoverable verb named: $r";; esac
  case "$r" in *restact_blocking_verbs*) bad "[$L] a 403 carries the list: $r";; *) ok "[$L] ... with no list";; esac
  stop_host
}

# creator_gate <label> [extra KEY=VAL env...]: `creator` is a right over an object's data, none over a verb on it
# (ADR-0232 D7). mia is the author, mo a moderator on `write`; their verbs are bound while the host is implicit.
creator_gate() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] needs openssl to mint JWTs"; return 0; }
  local AH OH MH W='Content-Type: application/wasm' name who verb
  start_host strict RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 "$@" || return 0
  AH="Authorization: Bearer $(mint alice)"; MH="Authorization: Bearer $(mint mia)"; OH="Authorization: Bearer $(mint mo)"
  code "[$L] alice creates the board" 201 -H "$AH" -X PUT -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner","sub:mia","sub:mo"],"create":["sub:mia","sub:mo"],"write":["owner","sub:mo","creator"],"delete":["owner","sub:mo","creator"]}}' "$B/act/board"
  for name in bare hers theirs fresh; do
    code "[$L] mia adds board/$name" 201 -H "$MH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/board/$name"
  done
  code "[$L] mo adds board/mods" 201 -H "$OH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/board/mods"

  KEEP_DATA=1 start_host implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 "$@" || return 0
  code "[$L] mia's verb on board/hers" 201 -H "$MH" -X POST -H "$W" --data-binary @"$DEMO" "$B/act/modules?verb=board/hers:v&kind=action&$WALL"
  code "[$L] mo's verb on mia's board/theirs" 201 -H "$OH" -X POST -H "$W" --data-binary @"$DEMO" "$B/act/modules?verb=board/theirs:v&kind=action&$WALL"
  KEEP_DATA=1 start_host strict RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 "$@" || return 0

  code "[$L] premise: mia changes her post" 204 -H "$MH" -X PUT -H "$JA" -d '{"k":"w"}' "$B/act/board/fresh"
  code "[$L] mia binds no verb to her post" 403 -H "$MH" -X POST -H "$W" --data-binary @"$DEMO" "$B/act/modules?verb=board/fresh:v&kind=action&$WALL"
  code "[$L] ... and nothing was registered" 404 -H "$MH" "$B/act/board/fresh:v/meta"
  for name in hers theirs; do
    verb="board/$name:v"
    code "[$L] mia does not replace the verb on board/$name" 403 -H "$MH" -X POST -H "$W" --data-binary @"$DEMO" "$B/act/modules?verb=$verb&kind=action&$WALL"
    code "[$L] ... nor by a code write" 403 -H "$MH" -X PUT -H "$W" --data-binary @"$DEMO" "$B/act/$verb/code"
    code "[$L] ... nor removes it" 403 -H "$MH" -X DELETE "$B/act/$verb/code"
    code "[$L] mia does not delete board/$name with its verb" 403 -H "$MH" -X DELETE "$B/act/board/$name"
    code "[$L] ... and the object is kept" 200 -H "$MH" "$B/act/board/$name"
  done
  code "[$L] control: mia's verb is kept" 200 -H "$MH" "$B/act/board/hers:v/code"
  code "[$L] control: mo's verb is kept" 200 -H "$OH" "$B/act/board/theirs:v/code"
  code "[$L] control: mia deletes her post with no verb" 204 -H "$MH" -X DELETE "$B/act/board/bare"
  # A moderator keeps the answer of any writer: a verb on an object it owns, none on another's.
  for who in "mods:201" "fresh:403"; do
    IFS=: read -r name verb <<<"$who"
    code "[$L] mo binds a verb on board/$name" "$verb" -H "$OH" -X POST -H "$W" --data-binary @"$DEMO" "$B/act/modules?verb=board/$name:m&kind=action&$WALL"
  done
  code "[$L] mo deletes its post with its verb" 204 -H "$OH" -X DELETE "$B/act/board/mods"
  stop_host
}

# store_fault_gate <mode> <label> [extra KEY=VAL env...] — restact#1082. A store READ error on the
# object a verb binds to is neither "absent" nor "owned by someone else": the deploy is refused 503
# for the owner and a stranger alike, under strict, and registers and creates nothing.
# The suite cannot inject a fault into a live host's code, so it makes a real one: the object's
# state file on the durable store is damaged (it no longer parses), which is exactly the read
# error a failing PostgreSQL connection would give. The file is put back afterwards to prove the
# fault was the only thing stopping the deploy (a transient fault), and that nothing changed.
store_fault_gate() {
  local m="$1" L="$2"; shift 2
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] store-fault gate needs openssl to mint JWTs"; return 0; }
  start_host "$m" RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  local AH BH sha f
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  code "[$L] alice creates and owns sf/one"        201 -H "$AH" -X PUT -H "$JA" -d '{"t":"a","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/sf/one"
  sha="$(printf '%s' 'sf/one' | openssl dgst -sha256 -r | cut -d' ' -f1)"
  f="$DATA/store/state/$sha.json"
  if [ ! -f "$f" ]; then bad "[$L] the state file of sf/one is not at $f (the fault cannot be injected)"; stop_host; return 0; fi
  cp "$f" "$f.keep"
  # Control: before the fault a stranger is refused 403 and the owner deploys.
  code "[$L] control: bob (non-owner) -> 403"      403 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sf/one:evil&kind=action&$WALL"
  printf '{ this is not json' >"$f"
  # The intercept: the object itself now answers 503 (the fault is live, not a changed route).
  code "[$L] the damaged object reads 503"         503 -H "$AH" -X GET "$B/act/sf/one"
  code "[$L] bob's deploy on the faulted object -> 503"   503 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sf/one:evil&kind=action&$WALL"
  code "[$L] alice's (owner) deploy on it -> 503"          503 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sf/one:ok&kind=action&$WALL"
  body "[$L] bob's 503 is the gate's own (authority cannot be checked)"   'authority over the object cannot be checked' -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sf/one:evil&kind=action&$WALL"
  body "[$L] alice's 503 is the gate's own (authority cannot be checked)" 'authority over the object cannot be checked' -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sf/one:ok&kind=action&$WALL"
  nbody "[$L] the 503 does not quote the stored bytes"     'this is not json' -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sf/one:evil&kind=action&$WALL"
  cp "$f.keep" "$f"
  code "[$L] nothing was registered (evil) -> 404" 404 -X GET "$B/act/sf/one:evil/code"
  code "[$L] nothing was registered (ok) -> 404"   404 -X GET "$B/act/sf/one:ok/code"
  code "[$L] alice still owns sf/one, data intact" 200 -H "$AH" -X GET "$B/act/sf/one"
  code "[$L] healed: bob is a non-owner again -> 403"      403 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sf/one:evil&kind=action&$WALL"
  code "[$L] healed: the owner deploys -> 201"             201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=sf/one:ok&kind=action&$WALL"
  stop_host
}

# empty_write_authority <label> [extra KEY=VAL env...] — a data-plane write whose body carries no
# properties is still a write: a caller without write authority over an existing object gets the
# refusal a write with a property gets (403 for a reader, 404 for a non-reader), and the object and
# its provenance are left as they were (restact#612).
empty_write_authority() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] needs openssl to mint JWTs"; return 0; }
  start_host strict RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  local AH BH
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  local OWN='{"t":"a","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}'
  local PUBP='{"t":"a","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}'
  code "[$L] alice creates ew/priv (owner-only)"  201 -H "$AH" -X PUT -H "$JA" -d "$OWN" "$B/act/ew/priv"
  code "[$L] alice creates ew/pub (public read)"  201 -H "$AH" -X PUT -H "$JA" -d "$PUBP" "$B/act/ew/pub"
  code "[$L] bob cannot read ew/priv -> 404"      404 -H "$BH" -X GET "$B/act/ew/priv"
  code "[$L] bob reads ew/pub -> 200"             200 -H "$BH" -X GET "$B/act/ew/pub"
  # The baselines: a write with a property.
  code "[$L] non-reader's write with a property -> 404"  404 -H "$BH" -X PUT -H "$JA" -d '{"t":"b"}' "$B/act/ew/priv"
  code "[$L] reader's write with a property -> 403"      403 -H "$BH" -X PUT -H "$JA" -d '{"t":"b"}' "$B/act/ew/pub"
  # The same write with an empty body.
  code "[$L] non-reader's EMPTY write -> 404"            404 -H "$BH" -X PUT -H "$JA" -d '{}' "$B/act/ew/priv"
  code "[$L] reader's EMPTY write -> 403"                403 -H "$BH" -X PUT -H "$JA" -d '{}' "$B/act/ew/pub"
  body "[$L] ew/priv unchanged"                          '"t":"a"' -H "$AH" -X GET "$B/act/ew/priv"
  body "[$L] ew/priv provenance still names alice"       '"subject":"alice"' -H "$AH" -X GET "$B/act/ew/priv?meta=provenance"
  nbody "[$L] ew/priv provenance never names bob"        '"bob"' -H "$AH" -X GET "$B/act/ew/priv?meta=provenance"
  nbody "[$L] ew/pub provenance never names bob"         '"bob"' -H "$AH" -X GET "$B/act/ew/pub?meta=provenance"
  code "[$L] the owner's empty write still proceeds"     204 -H "$AH" -X PUT -H "$JA" -d '{}' "$B/act/ew/pub"
  stop_host
}

# override_gate <label> [extra KEY=VAL env...] — implicit binding: saving code at an inherited path creates the
# caller's own definition and needs no object; saving again edits it.
override_gate() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] needs openssl to mint JWTs"; return 0; }
  start_host implicit RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  local AH BH W='Content-Type: application/wasm'
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  code "[$L] alice deploys ov/{id}:v"                201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=ov/{id}:v&kind=action&wall_ms=30000"
  code "[$L] bob saves without read -> 403"          403 -H "$BH" -X PUT -H "$W" --data-binary @"$DEMO" "$B/act/ov/1:v/code"
  code "[$L] alice lets anyone read it"              204 -H "$AH" -X PUT -H "$JA" -d '{"read":["public"]}' "$B/act/ov/{id}:v/policy"
  code "[$L] bob saves over it, no object -> 201"    201 -H "$BH" -X PUT -H "$W" --data-binary @"$DEMO" "$B/act/ov/1:v/code"
  code "[$L] bob saves again -> 204"                 204 -H "$BH" -X PUT -H "$W" --data-binary @"$DEMO" "$B/act/ov/1:v/code"
  code "[$L] the definition's owner edits hers -> 204" 204 -H "$AH" -X PUT -H "$W" --data-binary @"$DEMO" "$B/act/ov/{id}:v/code"
  code "[$L] alice may not write bob's -> 403"       403 -H "$AH" -X PUT -H "$W" --data-binary @"$DEMO" "$B/act/ov/1:v/code"
  code "[$L] bob sets the policy of his own -> 204"  204 -H "$BH" -X PUT -H "$JA" -d '{"read":["owner"]}' "$B/act/ov/1:v/policy"
  body "[$L] a policy write at an inherited path says to define it first" 'define it there first' -H "$AH" -X PUT -H "$JA" -d '{"read":["owner"]}' "$B/act/ov/2:v/policy"
  code "[$L] ... and is 404"                         404 -H "$AH" -X PUT -H "$JA" -d '{"read":["owner"]}' "$B/act/ov/2:v/policy"
  code "[$L] ... and stored nothing: bob still reads it" 200 -H "$BH" "$B/act/ov/2:v/code"
  stop_host
}

# write_authority_gate <mode> <label> [extra KEY=VAL env...] — a verb definition on an existing
# object needs WRITE authority over the object, not only ownership of it. alice owns wa/obj and
# narrows its $policy.write to a role she does not hold: the data plane then refuses her own data
# write, and every way of defining, replacing or removing a verb on it must refuse her too, with a
# 403 that names no principal, leaving the verb as it was. A control object whose policy admits her
# proves the refusals are not blanket, and a path-scoped sub-token for her subject defines nothing.
write_authority_gate() {
  local m="$1" L="$2"; shift 2
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] needs openssl to mint JWTs"; return 0; }
  start_host "$m" RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  local AH SUB SH before after
  AH="Authorization: Bearer $(mint alice)"
  local CLOSED='{"t":"a","$policy":{"read":["public"],"write":["role:editor"]}}'
  local ADMIT='{"t":"a","$policy":{"read":["public"],"write":["owner","role:editor"]}}'
  local U="$B/act/modules?verb=wa/obj:v&kind=action&$WALL"
  # alice deploys first (default policy), then closes the object to herself.
  code "[$L] alice creates wa/obj"                       201 -H "$AH" -X PUT -H "$JA" -d '{"t":"a"}' "$B/act/wa/obj"
  code "[$L] alice deploys wa/obj:v"                     201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$U"
  code "[$L] alice narrows \$policy.write to role:editor" 204 -H "$AH" -X PUT -H "$JA" -d "$CLOSED" "$B/act/wa/obj"
  # Intercept: the data plane itself refuses the owner now, so a 403 below is the write rule.
  code "[$L] premise: the owner may not PUT the object"   403 -H "$AH" -X PUT -H "$JA" -d '{"t":"b"}' "$B/act/wa/obj"
  before="$(curl -gs -H "$AH" "$B/act/wa/obj:v/meta")"
  code "[$L] POST /act/modules (replace) -> 403"          403 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$U"
  body "[$L] ... with the forbidden code"                '"restact_code":"forbidden"' -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$U"
  nbody "[$L] ... naming no principal"                   'alice' -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$U"
  code "[$L] PUT :v/code -> 403"                         403 -H "$AH" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/wa/obj:v/code"
  code "[$L] PUT :v/policy -> 403"                       403 -H "$AH" -X PUT -H "$JA" -d '{"execute":["public"]}' "$B/act/wa/obj:v/policy"
  code "[$L] PUT :v/props -> 403"                        403 -H "$AH" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"p"}]}' "$B/act/wa/obj:v/props"
  code "[$L] DELETE :v/code -> 403"                      403 -H "$AH" -X DELETE "$B/act/wa/obj:v/code"
  code "[$L] a fresh verb on the closed object -> 403"   403 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=wa/obj:w&kind=action&$WALL"
  code "[$L] ... and nothing was registered"             404 -H "$AH" -X GET "$B/act/wa/obj:w/meta"
  after="$(curl -gs -H "$AH" "$B/act/wa/obj:v/meta")"
  [ -n "$before" ] && [ "$before" = "$after" ] && ok "[$L] the verb is unchanged after every refusal" || bad "[$L] the verb changed: '$before' vs '$after'"

  # Controls: an owner the object policy admits manages the verb; a sub-token never does.
  code "[$L] control: alice creates wa/open (she may write)" 201 -H "$AH" -X PUT -H "$JA" -d "$ADMIT" "$B/act/wa/open"
  code "[$L] control: deploy on wa/open -> 201"          201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=wa/open:v&kind=action&$WALL"
  code "[$L] control: PUT :v/code on wa/open -> 204"     204 -H "$AH" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/wa/open:v/code"
  SUB="$(curl -gs -H "$AH" -X POST -H "$JA" -d '{"prefix":"wa/open"}' "$B/act/tokens/sub" | sed -n 's/.*"token":"\([^"]*\)".*/\1/p')"
  if [ -z "$SUB" ]; then bad "[$L] could not mint a sub-token"; else
    SH="Authorization: Bearer $SUB"
    code "[$L] control: the sub-token reads in its prefix" 200 -H "$SH" -X GET "$B/act/wa/open"
    code "[$L] sub-token PUT :v/code -> 403"             403 -H "$SH" -X PUT -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/wa/open:v/code"
    code "[$L] sub-token POST /act/modules -> 403"        403 -H "$SH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=wa/open:v&kind=action&$WALL"
    code "[$L] sub-token DELETE :v/code -> 403"          403 -H "$SH" -X DELETE "$B/act/wa/open:v/code"
  fi
  stop_host
}

# anchored_definitions <label> [extra KEY=VAL env...] — a definition never outlives the object it
# hangs from. A pattern definition (`x/{id}:v`, `x/{id}/sub/{id}:v`) is anchored at its leading
# literal prefix `x`. In a coupled mode:
#   * DELETE /act/x removes every definition anchored at x (not only the verbs bound exactly to x),
#     leaves the ones anchored at a sibling sharing the name prefix, and is all-or-nothing when
#     one of them is not the caller's to remove;
#   * the name created again by another principal inherits no dispatch from the old definitions
#     (checked live, after a restart over the same store, and on the stored deployments);
#   * a plain reown of x moves the definitions anchored at x.
anchored_definitions() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] anchored definitions need openssl to mint JWTs"; return 0; }
  local ALICE BOB CAROL OPT AH BH CH OH
  ALICE="$(mint alice)"; BOB="$(mint bob)"; CAROL="$(mint carol)"; OPT="$(mint op)"
  AH="Authorization: Bearer $ALICE"; BH="Authorization: Bearer $BOB"; CH="Authorization: Bearer $CAROL"; OH="Authorization: Bearer $OPT"
  start_host strict RESTACT_JWT_SECRET="$SECRET" RESTACT_ADMIN_REOWN=sub:op "$@" || return 0
  local DEP="$B/act/modules"

  # --- the sequence: bob defines under his object, deletes it, carol takes the name ----------
  code "[$L] bob creates the anchor zzanc"                201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/zzanc"
  code "[$L] bob creates the sibling zzancy"              201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/zzancy"
  code "[$L] bob: zzanc/{id}:x"                           201 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$DEP?verb=zzanc/{id}:x&kind=action&exec=public&$WALL"
  code "[$L] bob: zzanc/{id}/sub/{id}:y"                  201 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$DEP?verb=zzanc/{id}/sub/{id}:y&kind=action&exec=public&$WALL"
  code "[$L] bob: zzanc:own"                              201 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$DEP?verb=zzanc:own&kind=action&exec=public&$WALL"
  code "[$L] bob: zzancy/{id}:x (anchored at the sibling)" 201 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$DEP?verb=zzancy/{id}:x&kind=action&exec=public&$WALL"
  code "[$L] bob creates zzanc/0"                         201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/zzanc/0"
  # The control: the pattern verb dispatches under the anchor now, so a 404 below means it was removed.
  body "[$L] control: bob's pattern verb runs for alice under zzanc" "hi" -H "$AH" -X POST --data-binary 'echo hi' "$B/act/zzanc/0:x"
  code "[$L] bob deletes his child first"                204 -H "$BH" -X DELETE "$B/act/zzanc/0"
  code "[$L] bob deletes the anchor"                      204 -H "$BH" -X DELETE "$B/act/zzanc"
  code "[$L] the anchor is gone"                          404 -H "$BH" -X GET "$B/act/zzanc"
  code "[$L] zzanc/{id}:x was removed with it"            404 -H "$BH" -X GET "$B/act/zzanc/{id}:x/code"
  code "[$L] zzanc/{id}/sub/{id}:y was removed with it"   404 -H "$BH" -X GET "$B/act/zzanc/{id}/sub/{id}:y/code"
  code "[$L] zzanc:own was removed with it"               404 -H "$BH" -X GET "$B/act/zzanc:own/code"
  code "[$L] the sibling's definition survives"           200 -H "$BH" -X GET "$B/act/zzancy/{id}:x/code"
  code "[$L] carol takes the name"                        201 -H "$CH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/zzanc"
  code "[$L] alice creates a child under it"              201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/zzanc/1"
  code "[$L] nothing of bob's dispatches there"           404 -H "$AH" -X POST --data-binary 'echo hi' "$B/act/zzanc/1:x"
  code "[$L] nor at depth"                                404 -H "$AH" -X POST --data-binary 'echo hi' "$B/act/zzanc/1/sub/2:y"
  code "[$L] carol has no stranger's definition to remove" 404 -H "$CH" -X DELETE "$B/act/zzanc/{id}:x/code"
  # The same after a restart over the same store.
  KEEP_DATA=1 start_host strict RESTACT_JWT_SECRET="$SECRET" RESTACT_ADMIN_REOWN=sub:op "$@" || return 0
  code "[$L] after a restart: nothing dispatches"         404 -H "$AH" -X POST --data-binary 'echo hi' "$B/act/zzanc/1:x"
  code "[$L] after a restart: the definition is gone"     404 -H "$BH" -X GET "$B/act/zzanc/{id}:x/code"
  code "[$L] after a restart: the sibling's survives"     200 -H "$BH" -X GET "$B/act/zzancy/{id}:x/code"

  # --- all-or-nothing: one anchored definition is not the caller's -------------------------
  code "[$L] bob creates zf"                              201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/zf"
  code "[$L] bob: zf/{id}:mine"                           201 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$DEP?verb=zf/{id}:mine&kind=action&exec=public&$WALL"
  code "[$L] bob: zf/{id}/sub/{id}:theirs"                201 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$DEP?verb=zf/{id}/sub/{id}:theirs&kind=action&exec=public&$WALL"
  # Move only the deep definition to carol: a subtree reown at zf/{id}/sub selects it and not zf/{id}:mine.
  body "[$L] operator reowns zf/{id}/sub (subtree) bob -> carol" '"route":"zf/{id}/sub/{id}:theirs"' -H "$OH" -X POST -H "$JA" -d '{"from":"bob","to":"carol","path":"zf/{id}/sub","subtree":true}' "$B/admin/reown"
  code "[$L] bob's DELETE is refused (a definition is carol's)" 403 -H "$BH" -X DELETE "$B/act/zf"
  code "[$L] zf survived the refusal"                     200 -H "$BH" -X GET "$B/act/zf"
  code "[$L] bob's own definition survived the refusal"   200 -H "$BH" -X GET "$B/act/zf/{id}:mine/code"
  code "[$L] carol's definition survived the refusal"     200 -H "$CH" -X GET "$B/act/zf/{id}/sub/{id}:theirs/code"
  body "[$L] operator hands the definition back to bob"   '"route":"zf/{id}/sub/{id}:theirs"' -H "$OH" -X POST -H "$JA" -d '{"from":"carol","to":"bob","path":"zf/{id}/sub","subtree":true}' "$B/admin/reown"
  code "[$L] now bob's DELETE succeeds"                   204 -H "$BH" -X DELETE "$B/act/zf"
  code "[$L] and takes the rest with it"                  404 -H "$BH" -X GET "$B/act/zf/{id}:mine/code"

  # --- a plain reown moves the definitions anchored at the path ----------------------------
  code "[$L] bob creates zr"                              201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/zr"
  code "[$L] bob: zr/{id}:x"                              201 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$DEP?verb=zr/{id}:x&kind=action&exec=public&$WALL"
  code "[$L] bob: zr/{id}/sub/{id}:y"                     201 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$DEP?verb=zr/{id}/sub/{id}:y&kind=action&exec=public&$WALL"
  code "[$L] bob creates zr/lit"                          201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/zr/lit"
  code "[$L] bob: zr/lit:k (anchored at zr/lit)"          201 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$DEP?verb=zr/lit:k&kind=action&exec=public&$WALL"
  body "[$L] a plain reown lists the anchored definitions" '"route":"zr/{id}/sub/{id}:y"' -H "$OH" -X POST -H "$JA" -d '{"from":"bob","to":"alice","path":"zr","subtree":false}' "$B/admin/reown"
  code "[$L] bob can no longer manage zr/{id}:x"          403 -H "$BH" -X PUT -H "$JA" -d '{"execute":["public"]}' "$B/act/zr/{id}:x/policy"
  code "[$L] bob can no longer manage zr/{id}/sub/{id}:y" 403 -H "$BH" -X PUT -H "$JA" -d '{"execute":["public"]}' "$B/act/zr/{id}/sub/{id}:y/policy"
  code "[$L] alice manages zr/{id}:x"                     204 -H "$AH" -X PUT -H "$JA" -d '{"execute":["public"]}' "$B/act/zr/{id}:x/policy"
  code "[$L] a definition anchored at zr/lit stays bob's" 204 -H "$BH" -X PUT -H "$JA" -d '{"execute":["public"]}' "$B/act/zr/lit:k/policy"
  stop_host
}


# ancestry_guard <label> [extra KEY=VAL env...] — a write by P that would CREATE object X is refused
# `409 ancestor-claim` when anything below X belongs to someone else (an ownerless object belongs to
# no one P can be), on every creating path. Runs on a strict host with HS256 auth and an operator
# subject (`sub:op`); a restart over a store written without auth gives the ownerless legacy data.
ancestry_guard() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] the ancestor guard needs openssl to mint JWTs"; return 0; }
  local AH BH CH OH SIG="X-Restact-Operator-Exempt: ancestor-claim" CLAIM='"restact_code":"ancestor-claim"'
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  CH="Authorization: Bearer $(mint carol)"; OH="Authorization: Bearer $(mint op)"
  # --- legacy data written on an open host: no owner ------------------------------------------
  start_host implicit "$@" || return 0
  code "[$L] open host: legacy leg/doc written without a credential" 201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/leg/doc"
  KEEP_DATA=1 start_host strict RESTACT_JWT_SECRET="$SECRET" RESTACT_ADMIN_REOWN=sub:op "$@" || return 0
  log_has "[$L] the boot posture line says the guard is on" "ancestor-creation guard: on ("
  log_has "[$L] ... and names the operator exemption" "operator exemption: [sub:op] (RESTACT_ADMIN_REOWN)"
  body "[$L] discovery advertises ancestor-creation-guard" '"ancestor-creation-guard"' -X GET "$B/.well-known/restact"
  code "[$L] ownerless descendant: bob may not create above it" 409 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/leg"
  code "[$L] ownerless descendant: nor may alice"              409 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/leg"
  code "[$L] the refused create stored nothing"                404 -H "$AH" -X GET "$B/act/leg"
  code "[$L] ... as bob, who would own it, sees too"           404 -H "$BH" -X GET "$B/act/leg"

  # --- the rule and its fixed refusal ----------------------------------------------------------
  code "[$L] alice creates ag/a/b"                             201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ag/a/b"
  code "[$L] bob creating ag/a above it -> 409"                409 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ag/a"
  body "[$L] ... with the ancestor-claim code"                 "$CLAIM" -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ag/a"
  body "[$L] ... and the fixed detail"                         "cannot create 'ag/a': objects or verb definitions at or below it might belong to another principal" -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ag/a"
  body "[$L] ... that says it is not retryable"                "This is not retryable" -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ag/a"
  nbody "[$L] ... never naming the owner"                      'alice' -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ag/a"
  nbody "[$L] ... nor the foreign object"                      'ag/a/b' -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ag/a"
  code "[$L] the refused create stored nothing"                404 -H "$BH" -X GET "$B/act/ag/a"
  code "[$L] a non-JSON create is refused alike"               409 -H "$BH" -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'raw' "$B/act/ag/a"
  code "[$L] the descendant's owner creates the ancestor"      201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ag/a"
  code "[$L] control: bob creates where nothing lies below"    201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ag/free"
  code "[$L] bob's own descendant"                             201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ag/m/n"
  code "[$L] bob creates above his own descendant"             201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ag/m"
  log_has "[$L] the operator log names the refusal"            "ancestor-claim: refused create of 'ag/a' by bob at"
  log_has "[$L] ... and the first foreign object and owner"    "first foreign object 'ag/a/b' owned by alice"

  # --- wildcard characters in a path are literal -----------------------------------------------
  code "[$L] alice creates wx/doc"                             201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/wx/doc"
  code "[$L] bob creates 'w_' (no object below it)"            201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/w_"
  code "[$L] alice creates u_/doc"                             201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/u_/doc"
  code "[$L] bob creating 'u_' above it -> 409"                409 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/u_"
  code "[$L] alice creates pz/doc"                             201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/pz/doc"
  code "[$L] bob creates 'p%' (no object below it)"            201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/p%25"
  code "[$L] alice creates q%/doc"                             201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/q%25/doc"
  code "[$L] bob creating 'q%' above it -> 409"                409 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/q%25"

  # --- an accessor, hook or declaration cannot be planted on an ancestor someone else's data lies under
  local k kind
  for k in get update set delete; do
    kind=action; [ "$k" = get ] && kind=function
    code "[$L] alice creates acc$k/doc"                        201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/acc$k/doc"
    code "[$L] bob cannot create the anchor acc$k above it"    409 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/acc$k"
    code "[$L] bob's :$k accessor has no anchor to hang from"  409 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$([ "$k" = get ] && echo "$WC" || echo "$OP")" "$B/act/modules?verb=acc$k/{id}:$k&kind=$kind&$WALL"
    code "[$L] alice's acc$k/doc is untouched"                 200 -H "$AH" -X GET "$B/act/acc$k/doc"
  done
  code "[$L] alice creates hk/doc"                             201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/hk/doc"
  code "[$L] bob cannot create the anchor hk"                  409 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/hk"
  code "[$L] bob's onCreate hook has no anchor"                409 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=hk/{id}:onCreate&kind=action&$WALL"
  code "[$L] no hook was registered"                           404 -H "$AH" -X GET "$B/act/hk/{id}:onCreate/code"
  code_not2xx "[$L] a declaration on the claimed ancestor"         -H "$BH" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"p"}]}' "$B/act/hk/{id}:onCreate/props"

  # --- the operator exemption: direct request, explicit signal ---------------------------------
  code "[$L] alice creates ex/a/b"                             201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ex/a/b"
  code "[$L] the operator without the signal -> 409"           409 -H "$OH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ex/a"
  code "[$L] the operator with another value -> 409"           409 -H "$OH" -H "X-Restact-Operator-Exempt: yes" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ex/a"
  code "[$L] a non-operator with the signal -> 409"            409 -H "$BH" -H "$SIG" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ex/a"
  code "[$L] nothing was stored by a refused attempt"          404 -H "$OH" -X GET "$B/act/ex/a"
  code "[$L] ... nor for the non-operator"                     404 -H "$BH" -X GET "$B/act/ex/a"
  log_has2 "[$L] the log says the signal was absent"           "ancestor-claim: " "'ex/a'" "signal"
  code "[$L] the operator with the signal is admitted"         201 -H "$OH" -H "$SIG" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/ex/a"
  log_has "[$L] the exempt create is logged"                   "ancestor-claim: exempt create of 'ex/a' by sub:op"
  body "[$L] the exempt object is the operator's own"          '"subject":"op"' -H "$OH" -X GET "$B/act/ex/a?meta=provenance"
  code "[$L] the exemption covers ownerless legacy data too"   201 -H "$OH" -H "$SIG" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/leg"
  stop_host
}

# ancestry_guard_verbs <label> <binding|-> [extra KEY=VAL env...] — the verb tier. A bound set that
# would create the bound object, and a foreign set-at, are refused AT THE CALL: uncaught, the caller
# sees `409 ancestor-claim`; caught, the verb sees the code. The same through accessor dispatch, and an
# operator's verb frame gets no exemption. `-` leaves the binding mode unset (an authenticated host
# then defaults to strict), which is the switch cell: the worker is spawned without the JWT secret and
# must still enforce. The commit-time backstop runs at the default consistency level.
ancestry_guard_verbs() {
  local L="$1" mode="$2"; shift 2
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] needs openssl to mint JWTs"; return 0; }
  start_host "$mode" RESTACT_JWT_SECRET="$SECRET" RESTACT_ADMIN_REOWN=sub:op "$@" || return 0
  need_js "$L" || { stop_host; return 0; }
  local AH BH OH SIG="X-Restact-Operator-Exempt: ancestor-claim" CLAIM='"restact_code":"ancestor-claim"' JS='Content-Type: text/javascript' Q='&kind=action&exec=public&lang=text/javascript'
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"; OH="Authorization: Bearer $(mint op)"
  local DEP="$B/act/modules"
  local SET='function invoke(i){ obj.set("k","v"); return "ok"; }'
  local SETTRY='function invoke(i){ try { obj.set("k","v"); return "no-error"; } catch(e){ return "caught:" + (String(e && e.message).indexOf("ancestor-claim") >= 0 ? "ancestor-claim" : String(e && e.message)); } }'
  local AT='function invoke(i){ obj.setAt("vtx/shared","k","v"); return "ok"; }'
  local ATTRY='function invoke(i){ try { obj.setAt("vtx/shared","k","v"); return "no-error"; } catch(e){ return "caught:" + (String(e && e.message).indexOf("ancestor-claim") >= 0 ? "ancestor-claim" : String(e && e.message)); } }'
  code "[$L] alice creates the anchor vt"                      201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/vt"
  code "[$L] deploy vt/{id}:mk"                                201 -H "$AH" -X POST -H "$JS" --data-binary "$SET" "$DEP?verb=vt/{id}:mk$Q&$WALL"
  code "[$L] deploy vt/{id}:try"                               201 -H "$AH" -X POST -H "$JS" --data-binary "$SETTRY" "$DEP?verb=vt/{id}:try$Q&$WALL"
  code "[$L] deploy vt/{id}:at"                                201 -H "$AH" -X POST -H "$JS" --data-binary "$AT" "$DEP?verb=vt/{id}:at$Q&$WALL"
  code "[$L] deploy vt/{id}:atry"                              201 -H "$AH" -X POST -H "$JS" --data-binary "$ATTRY" "$DEP?verb=vt/{id}:atry$Q&$WALL"
  code "[$L] alice's object below the bound instance"          201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/vt/7/c"
  code "[$L] alice's object below the set-at target"           201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/vtx/shared/c"
  # controls: the same verbs where nothing foreign lies below
  body "[$L] control: bob's bound set creates vt/9"            "ok" -H "$BH" -X POST "$B/act/vt/9:mk"
  body "[$L] control: the caller owns what it created"         '"subject":"bob"' -H "$BH" -X GET "$B/act/vt/9?meta=provenance"
  code "[$L] bob's bound set creating vt/7 above alice's -> 409" 409 -H "$BH" -X POST "$B/act/vt/7:mk"
  body "[$L] ... uncaught, with the ancestor-claim code"       "$CLAIM" -H "$BH" -X POST "$B/act/vt/7:mk"
  code "[$L] the refused bound create stored nothing"          404 -H "$BH" -X GET "$B/act/vt/7"
  body "[$L] a verb that catches sees the code"                "caught:ancestor-claim" -H "$BH" -X POST "$B/act/vt/7:try"
  code "[$L] bob's set-at above alice's -> 409"                409 -H "$BH" -X POST "$B/act/vt/8:at"
  body "[$L] ... with the ancestor-claim code"                 "$CLAIM" -H "$BH" -X POST "$B/act/vt/8:at"
  body "[$L] set-at: a verb that catches sees the code"        "caught:ancestor-claim" -H "$BH" -X POST "$B/act/vt/8:atry"
  code "[$L] the refused set-at stored nothing"                404 -H "$BH" -X GET "$B/act/vtx/shared"
  body "[$L] the descendant's owner may create above it"       "ok" -H "$AH" -X POST "$B/act/vt/7:mk"
  # the same refusal through accessor dispatch: a PATCH is turned into a :set verb call
  code "[$L] deploy the :set accessor"                         201 -H "$AH" -X POST -H "$JS" --data-binary "$SET" "$DEP?verb=vt/{id}:set$Q&$WALL"
  code "[$L] alice's object below vt/5"                        201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/vt/5/c"
  code "[$L] accessor dispatch: bob's PATCH vt/5 -> 409"       409 -H "$BH" -X PATCH -H "$JA" -d '{"k":"v"}' "$B/act/vt/5"
  body "[$L] ... with the ancestor-claim code"                 "$CLAIM" -H "$BH" -X PATCH -H "$JA" -d '{"k":"v"}' "$B/act/vt/5"
  code "[$L] control: the accessor creates vt/6"               200 -H "$BH" -X PATCH -H "$JA" -d '{"k":"v"}' "$B/act/vt/6"
  # a verb frame is never the operator
  code "[$L] alice's object below vt/3"                        201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/vt/3/c"
  code "[$L] the operator invoking a creating verb is refused" 409 -H "$OH" -H "$SIG" -X POST "$B/act/vt/3:mk"
  body "[$L] ... with the ancestor-claim code"                 "$CLAIM" -H "$OH" -H "$SIG" -X POST "$B/act/vt/3:mk"
  log_hasnt "[$L] no exempt create was logged for the verb"    "exempt create of 'vt/3'"
  # the commit-time backstop (default consistency only): the bound create passes its call-time check,
  # then a composed run-as-owner callee commits an object of alice's below it before the commit.
  case "$*" in
    *RESTACT_CONSISTENCY=atomic-invocation*) : ;;
    *)
      code "[$L] deploy the run-as-owner callee"               201 -H "$AH" -X POST -H "$JS" --data-binary "$SET" "$DEP?verb=vt/{id}/{id}:cm&runs_as=owner$Q&$WALL"
      code "[$L] deploy the outer verb"                        201 -H "$AH" -X POST -H "$JS" --data-binary 'function invoke(i){ obj.set("k","v"); compose("vt/12/c:cm",""); return "ok"; }' "$DEP?verb=vt/{id}:bk&calls=*:cm$Q&$WALL"
      code "[$L] the outer create is refused at commit"        409 -H "$BH" -X POST "$B/act/vt/12:bk"
      body "[$L] ... with the ancestor-claim code"             "$CLAIM" -H "$BH" -X POST "$B/act/vt/12:bk"
      code "[$L] control: the callee ran and created vt/12/c"  200 -H "$AH" -X GET "$B/act/vt/12/c"
      code "[$L] the refused commit left no vt/12"             404 -H "$BH" -X GET "$B/act/vt/12"
      log_has "[$L] the discard is logged"                     "warning: ancestry guard discarded"
      ;;
  esac
  stop_host
}

# ancestry_guard_defs <label> [extra KEY=VAL env...] — verb definitions count as claims under a
# coupled mode only. A definition whose anchor object was never created (it predates the mode) is
# foreign to everyone but its owner; under implicit binding with policy inheritance a pattern is not.
ancestry_guard_defs() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] needs openssl to mint JWTs"; return 0; }
  local AH BH
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  start_host implicit RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  code "[$L] implicit host: alice's pattern with no anchor object" 201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=or/p/{id}:v&kind=action&exec=public&$WALL"
  KEEP_DATA=1 start_host strict RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  code "[$L] strict: bob creating the anchor of alice's definition -> 409" 409 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/or/p"
  body "[$L] ... with the ancestor-claim code" '"restact_code":"ancestor-claim"' -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/or/p"
  code "[$L] the refused create stored nothing"                404 -H "$BH" -X GET "$B/act/or/p"
  code "[$L] the definition's owner creates its anchor"        201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/or/p"
  start_host implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 "$@" || return 0
  code "[$L] implicit+inheritance: alice's pattern"            201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=or2/p/{id}:v&kind=action&exec=public&$WALL"
  code "[$L] a foreign pattern does not refuse the create"     201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/or2/p"
  stop_host
}

# ancestry_guard_switch <label> [extra KEY=VAL env...] — the guard is on wherever authentication is
# configured, since a folder's $policy can hand reading down in every mode (ADR-0226), and discovery
# says so.
ancestry_guard_switch() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] needs openssl to mint JWTs"; return 0; }
  local AH BH
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  # on: authenticated, explicitly implicit, inheritance off
  start_host implicit RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  body "[$L] implicit, inheritance off: the token is advertised" '"ancestor-creation-guard"' -X GET "$B/.well-known/restact"
  log_has "[$L] the boot line names the binding" "ancestor-creation guard: on (implicit binding, objects only)"
  code "[$L] alice creates sw/a/b"                             201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/sw/a/b"
  code "[$L] bob creating sw/a -> 409"                         409 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/sw/a"
  # off: no authentication
  start_host strict "$@" || return 0
  nbody "[$L] no authentication: the token is not advertised"  '"ancestor-creation-guard"' -X GET "$B/.well-known/restact"
  log_has "[$L] the boot line says why" "ancestor-creation guard: off (no authentication configured)"
  code "[$L] open host: a descendant"                          201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/sw/a/b"
  code "[$L] open host: then its parent"                       201 -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/sw/a"
  # with policy inheritance and an operator
  start_host implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 RESTACT_ADMIN_REOWN=sub:op "$@" || return 0
  body "[$L] implicit + inheritance: the token is advertised"  '"ancestor-creation-guard"' -X GET "$B/.well-known/restact"
  log_has "[$L] the boot line names the operator exemption" "ancestor-creation guard: on (implicit binding, objects only); operator exemption: [sub:op] (RESTACT_ADMIN_REOWN)"
  code "[$L] alice creates sw/a/b"                             201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/sw/a/b"
  code "[$L] bob creating sw/a -> 409"                         409 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/sw/a"
  # on without an operator
  start_host strict RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  log_has "[$L] no operator: the boot line says none" "operator exemption: none (RESTACT_ADMIN_REOWN unset)"
  stop_host
}

# audit_run [KEY=VAL env...] — run `restactd audit ancestry` over $DATA (the host already stopped);
# the output lands in AUDIT_OUT and the exit code in AUDIT_RC. The audit reads the guard's switch
# (ADR-0118 D2) from its own environment, so the caller passes the auth, binding and inheritance
# env the store's host ran with (or, for an upgrade audit, the guard-on env being moved to).
audit_run() {
  AUDIT_OUT="$(env -u RESTACT_OBJECT_BINDING -u RESTACT_JWT_SECRET -u RESTACT_POLICY_INHERITANCE -u RESTACT_ISOLATION RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd audit ancestry 2>"$LOG.audit")"
  AUDIT_RC=$?
}

# ancestry_audit <label> [extra KEY=VAL env...] — `restactd audit ancestry` (ADR-0118 D11,
# restact#392): exit 3 on a seeded claim, exit 0 on a clean store, and it writes nothing. The claim
# is seeded by an operator with the exemption: bob below, alice (a RESTACT_ADMIN_REOWN subject on the
# host, not in the audit's environment) above.
ancestry_audit() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] needs openssl to mint JWTs"; return 0; }
  local AH BH before after
  # The stock bootstrap stays in the store: its demo and docs verbs hang off objects an implicit host
  # never creates, so only a coupled-mode audit would call them orphans. The audit env is the upgrade
  # one: auth, implicit binding (orphans out of scope, D3) and inheritance on (the guard is on, D2).
  # BOOTENV is what start_host gives a host: the audit recomputes the bootstrap from the same files.
  local BOOTENV="RESTACT_SEED_DIRS=$RESTACT_SEED_DIRS"
  local AENV="RESTACT_JWT_SECRET=$SECRET RESTACT_OBJECT_BINDING=implicit RESTACT_POLICY_INHERITANCE=1 $BOOTENV"
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  # a clean store: two principals, no ancestor above a foreign object
  start_host implicit RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  code "[$L] clean: alice writes au/a"       201 -H "$AH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/au/a"
  code "[$L] clean: bob writes bu/b/leaf"    201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/bu/b/leaf"
  stop_host
  audit_run $AENV "$@"
  [ "$AUDIT_RC" = 0 ] && ok "[$L] audit of a clean store exits 0" || bad "[$L] audit of a clean store: wanted exit 0, got $AUDIT_RC ($AUDIT_OUT)"
  case "$(printf '%s\n' "$AUDIT_OUT" | tail -n1)" in
    "ancestry-audit: done (0 claimed ancestors, 0 precedence changes, 0 orphan definitions)") ok "[$L] ... and ends with the done line";;
    *) bad "[$L] clean done line wrong: '$AUDIT_OUT'";;
  esac
  # a seeded claim: bob writes below, then alice writes the ancestor above him
  start_host implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_ADMIN_REOWN=sub:alice "$@" || return 0
  code "[$L] claim: bob writes cl/x/leaf"    201 -H "$BH" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/cl/x/leaf"
  code "[$L] claim: alice writes cl/x with the exemption" 201 -H "$AH" -H "X-Restact-Operator-Exempt: ancestor-claim" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/cl/x"
  stop_host
  before="$(find "$DATA" -type f -exec sha256sum {} + | sort -k2)"
  audit_run $AENV "$@"
  [ "$AUDIT_RC" = 3 ] && ok "[$L] audit of a seeded claim exits 3" || bad "[$L] seeded claim: wanted exit 3, got $AUDIT_RC ($AUDIT_OUT)"
  printf '%s\n' "$AUDIT_OUT" | grep '^ancestry-audit:' | grep -v 'done (' | grep 'cl/x' | grep 'alice' | grep -q 'POST /admin/reown' \
    && ok "[$L] ... a finding line names cl/x, its owner and the remediation" || bad "[$L] no finding line for cl/x with owner and remediation: '$AUDIT_OUT'"
  case "$(printf '%s\n' "$AUDIT_OUT" | tail -n1)" in
    "ancestry-audit: done (1 claimed ancestors, 0 precedence changes, 0 orphan definitions)") ok "[$L] ... and the done line counts one claimed ancestor";;
    *) bad "[$L] claim done line wrong: '$AUDIT_OUT'";;
  esac
  after="$(find "$DATA" -type f -exec sha256sum {} + | sort -k2)"
  [ "$before" = "$after" ] && ok "[$L] the audit left every store file byte-identical" || bad "[$L] the audit changed the store"
  # a stock open host: default bootstrap (demo, render, JS examples when present), no auth, no seeding
  start_host - "$@" || return 0
  stop_host
  audit_run $BOOTENV "$@"
  [ "$AUDIT_RC" = 0 ] && ok "[$L] audit of a stock open host's store exits 0" || bad "[$L] stock open host: wanted exit 0, got $AUDIT_RC ($AUDIT_OUT)"
  case "$(printf '%s\n' "$AUDIT_OUT" | tail -n1)" in
    "ancestry-audit: done (0 claimed ancestors, 0 precedence changes, 0 orphan definitions)") ok "[$L] ... and ends with the zero done line";;
    *) bad "[$L] stock open host done line wrong: '$AUDIT_OUT'";;
  esac
  # a stock HS256 host (strict by default): its bootstrap is classed host-bootstrap and not counted
  start_host - RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  stop_host
  audit_run $BOOTENV RESTACT_JWT_SECRET="$SECRET" "$@"
  [ "$AUDIT_RC" = 0 ] && ok "[$L] audit of a stock HS256 host's store exits 0" || bad "[$L] stock HS256 host: wanted exit 0, got $AUDIT_RC ($AUDIT_OUT)"
  case "$(printf '%s\n' "$AUDIT_OUT" | tail -n1)" in
    "ancestry-audit: done (0 claimed ancestors, 0 precedence changes, 0 orphan definitions)") ok "[$L] ... and ends with the zero done line";;
    *) bad "[$L] stock HS256 host done line wrong: '$AUDIT_OUT'";;
  esac
  printf '%s\n' "$AUDIT_OUT" | grep '^ancestry-audit:' | grep 'host-bootstrap' | grep -q docs \
    && ok "[$L] ... and the docs tree is listed as host-bootstrap" || bad "[$L] no host-bootstrap line for docs: '$AUDIT_OUT'"
  # the same store audited without the docs files to match against: the fail-safe case reports them
  audit_run RESTACT_SEED_DIRS="$(pwd)/examples" RESTACT_JWT_SECRET="$SECRET" "$@"
  [ "$AUDIT_RC" = 3 ] && ok "[$L] with no docs files to match, the bootstrap objects are reported (exit 3)" || bad "[$L] docs dir absent: wanted exit 3, got $AUDIT_RC ($AUDIT_OUT)"
  # usage and store-root refusals never reach stdout
  local empty; empty="$(mktemp -d "${TMPDIR:-/tmp}/restact-objbind-empty.XXXXXX")"
  AUDIT_OUT="$(env RESTACT_DATA_DIR="$empty" ./target/debug/restactd audit ancestry 2>"$LOG.audit")"; AUDIT_RC=$?
  [ "$AUDIT_RC" = 2 ] && [ -z "$AUDIT_OUT" ] && ok "[$L] an empty directory is exit 2 with nothing on stdout" || bad "[$L] empty dir: rc $AUDIT_RC stdout '$AUDIT_OUT'"
  [ -z "$(ls -A "$empty")" ] && ok "[$L] ... and the audit created nothing in it" || bad "[$L] the audit wrote into an empty directory"
  rmdir "$empty" 2>/dev/null
}

# kept_rule_gate <label> [extra KEY=VAL env...] — a data property that `public` cannot read is kept while objects it
# may cover are stored: dropping it, deleting its verb's code or the object the verb is bound to is 409. Once the
# rule is opened the object DELETE goes through and takes the verb with it.
kept_rule_gate() {
  local L="$1"; shift
  command -v openssl >/dev/null 2>&1 || { echo "  (skip) [$L] kept-rule gate needs openssl to mint JWTs"; return 0; }
  start_host strict RESTACT_JWT_SECRET="$SECRET" "$@" || return 0
  local AH CLOSED OPENED NONE='{"dataProperties":[]}'
  AH="Authorization: Bearer $(mint alice)"
  CLOSED='{"dataProperties":[{"name":"note","acl":{"read":["owner"]}}]}'
  OPENED='{"dataProperties":[{"name":"note","scope":"instance","acl":{"read":["public"]}}]}'
  code "[$L] alice creates kr" 201 -H "$AH" -X PUT -H "$JA" -d '{"t":"a"}' "$B/act/kr"
  code "[$L] alice deploys kr/{id}:v" 201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=kr/{id}:v&kind=action&$WALL"
  code "[$L] ... declaring a property only the owner reads" 204 -H "$AH" -X PUT -H "$JA" -d "$CLOSED" "$B/act/kr/{id}:v/props"
  code "[$L] alice stores kr/1" 201 -H "$AH" -X PUT -H "$JA" -d '{"note":"n1"}' "$B/act/kr/1"
  code "[$L] a props write that drops the name -> 409" 409 -H "$AH" -X PUT -H "$JA" -d "$NONE" "$B/act/kr/{id}:v/props"
  code "[$L] a code delete -> 409" 409 -H "$AH" -X DELETE "$B/act/kr/{id}:v/code"
  code "[$L] the object DELETE -> 409" 409 -H "$AH" -X DELETE "$B/act/kr"
  body "[$L] ... with the object-binding code" '"restact_code":"object-binding"' -H "$AH" -X DELETE "$B/act/kr"
  body "[$L] ... listing the verb" '"restact_blocking_verbs":["kr/{id}:v"]' -H "$AH" -X DELETE "$B/act/kr"
  code "[$L] the object stays" 200 -H "$AH" "$B/act/kr"
  code "[$L] alice opens the rule" 204 -H "$AH" -X PUT -H "$JA" -d "$OPENED" "$B/act/kr/{id}:v/props"
  code "[$L] then the object DELETE goes through" 204 -H "$AH" -X DELETE "$B/act/kr"
  code "[$L] ... and removes the verb" 404 -H "$AH" "$B/act/kr/{id}:v/code"
  body "[$L] the stored value is still there" '"note":"n1"' -H "$AH" "$B/act/kr/1"
  stop_host
}

say "Build host + guests"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest component demo || { echo "demo build failed"; exit 2; }
build_guest component render-html || { guests_prebuilt && exit 2; echo "  (warn) render-html build failed — renderHTML checks will skip"; }

for mode in implicit strict; do
  say "Mode: $mode (in-process backend)"
  start_host "$mode" || continue
  gate_checks "$mode"
  core_smoke "$mode"
  refuse_cascade_checks "$mode"
done

say "Fresh exact key under a foreign object path, two principals (ADR-0079)"
fresh_key_gate "strict/auth"
say "A store read error on the bound object refuses the deploy 503 (restact#1082)"
store_fault_gate strict "strict/store-fault"

say "Saving code over an inherited verb (implicit binding)"
override_gate "implicit/override"
override_gate "implicit/override/isolation" RESTACT_ISOLATION=process

say "A verb definition needs write authority over the object, not only ownership"
write_authority_gate strict "strict/write-authority"
say "Definitions never outlive their anchor, three principals (restact#373)"
anchored_definitions "strict/auth"
say "An empty-body write needs write authority (restact#612)"
empty_write_authority "strict/auth"
say "A read rule that public does not pass is kept while objects are stored"
kept_rule_gate "strict/kept-rule"
kept_rule_gate "strict/kept-rule/isolation" RESTACT_ISOLATION=process

say "The ancestor-creation guard: data plane, accessors, exemption (restact#292)"
ancestry_guard "guard/strict"
say "... the verb tier, binding unset (an authenticated host defaults to strict)"
ancestry_guard_verbs "guard/verbs/default" -
ancestry_guard_verbs "guard/verbs/default/atomic" - RESTACT_CONSISTENCY=atomic-invocation
say "... the verb tier, implicit binding with policy inheritance"
ancestry_guard_verbs "guard/verbs/inherit" implicit RESTACT_POLICY_INHERITANCE=1
say "... definitions as claims"
ancestry_guard_defs "guard/defs"
say "... the switch and discovery"
ancestry_guard_switch "guard/switch"
say "... the offline audit (restactd audit ancestry, restact#392)"
ancestry_audit "audit"

# restact#282 / ruling 125 — an authentication-configured host defaults to `strict`.
# RED before the fix: the unset default is `implicit` even with RESTACT_JWT_SECRET.
say "Default binding on an authenticated host is strict (restact#282)"
if command -v openssl >/dev/null 2>&1; then
  start_host - RESTACT_JWT_SECRET="$SECRET" || true
  AH="Authorization: Bearer $(mint alice)"
  body "[default/auth] discovery advertises objectBinding=strict" '"objectBinding":"strict"' -X GET "$B/.well-known/restact"
  code "[default/auth] deploy on a missing object -> 409" 409 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=dflt/none:do&kind=action&$WALL"
  grep -q 'RESTACT_OBJECT_BINDING' "$LOG" && bad "[default/auth] no binding warning expected" || ok "[default/auth] no binding warning"
  # ADR-0113 §2.4 matrix under the default (two principals): foreign 403, a
  # leading-wildcard route 403 for a non-operator, DELETE cascade, and bob's declaration refused.
  BH="Authorization: Bearer $(mint bob)"
  # bob reads both, so his refusals are 403s and not the hidden answer
  SHARED='{"t":"a","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}'
  code "[default/auth] alice creates+owns dflt/one"          201 -H "$AH" -X PUT -H "$JA" -d "$SHARED" "$B/act/dflt/one"
  code "[default/auth] bob deploys onto alice's object -> 403" 403 -H "$BH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=dflt/one:evil&kind=action&$WALL"
  code "[default/auth] alice (owner) deploys -> 201"          201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=dflt/one:ok&kind=action&$WALL"
  code "[default/auth] leading-wildcard route -> 403 for a non-operator" 403 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb={id}:x&kind=action&$WALL"
  code "[default/auth] alice creates+owns dflt/two"          201 -H "$AH" -X PUT -H "$JA" -d "$SHARED" "$B/act/dflt/two"
  code "[default/auth] alice deploys dflt/two:v -> 201"      201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=dflt/two:v&kind=action&$WALL"
  code "[default/auth] bob's PUT props under alice's tree -> 403" 403 -H "$BH" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"p"}]}' "$B/act/dflt/two:v/props"
  code "[default/auth] alice DELETEs dflt/one -> 204"        204 -H "$AH" -X DELETE "$B/act/dflt/one"
  code "[default/auth] DELETE cascaded to dflt/one:ok -> 404" 404 -X GET "$B/act/dflt/one:ok/code"
  # explicit implicit stays possible, with a boot warning (ruling 130 F4)
  start_host implicit RESTACT_JWT_SECRET="$SECRET" || true
  body "[implicit/auth] explicit implicit is honored" '"objectBinding":"implicit"' -X GET "$B/.well-known/restact"
  grep -q '^warning: RESTACT_OBJECT_BINDING=implicit on a host with authentication configured' "$LOG" && ok "[implicit/auth] boot warning present" || bad "[implicit/auth] boot warning missing (see $LOG)"
  # an unrecognized value on an authenticated host falls back closed
  start_host bogus RESTACT_JWT_SECRET="$SECRET" || true
  body "[bogus/auth] unrecognized value falls back to strict" '"objectBinding":"strict"' -X GET "$B/.well-known/restact"
  # anonymous host: unchanged (implicit, silent)
  start_host - || true
  body "[default/anon] anonymous default stays implicit" '"objectBinding":"implicit"' -X GET "$B/.well-known/restact"
else
  echo "  (skip) [default/auth] needs openssl to mint JWTs"
fi

say "Object-delete cascade needs manage on each bound verb"
cascade_manage_gate "cascade-manage"

say "Object-delete cascade over elevated verbs, both executors (ADR-0217)"
elevated_delete_gate "elevated"
elevated_delete_gate "elevated/iso" RESTACT_ISOLATION=process

say "The creator of an object below a folder binds no verb to it, both executors (ADR-0232)"
creator_gate "creator"
creator_gate "creator/iso" RESTACT_ISOLATION=process

say "Parity: verb-execution legs under process isolation (ADR-0019)"
for mode in implicit strict; do
  say "Mode: $mode (process isolation)"
  start_host "$mode" RESTACT_ISOLATION=process || continue
  grep -q 'per-request worker process' "$LOG" && ok "[$mode/iso] worker isolation enabled" || bad "[$mode/iso] isolation not enabled (see $LOG)"
  gate_checks "$mode"
  core_smoke "$mode"   # the invoke here runs in a worker subprocess
  refuse_cascade_checks "$mode"
done

# The gate itself runs parent-side, but these two legs dispatch a verb (fresh_key_gate invokes
# ws/bobws:pageView, anchored_definitions dispatches through the worker's registry), so they run
# here too. The other gate, data-plane and offline-audit legs never reach a worker and run once.
say "Fresh-key gate parity under process isolation"
fresh_key_gate "strict/auth/iso" RESTACT_ISOLATION=process
say "Anchored definitions under process isolation"
anchored_definitions "strict/auth/iso" RESTACT_ISOLATION=process

say "The ancestor-creation guard (verb tier) under process isolation (restact#292)"
ancestry_guard_verbs "guard/verbs/default/iso" - RESTACT_ISOLATION=process
ancestry_guard_verbs "guard/verbs/default/atomic/iso" - RESTACT_ISOLATION=process RESTACT_CONSISTENCY=atomic-invocation
ancestry_guard_verbs "guard/verbs/inherit/iso" implicit RESTACT_ISOLATION=process RESTACT_POLICY_INHERITANCE=1

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
