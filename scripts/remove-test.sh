#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Removing an object property (ADR-0127).
#
# Phase A, the data plane (feature `put-null-removes`): a `null` member in a `PUT /v1/<obj>`
# removes that property. This black-box suite starts its own host under HS256 auth and asserts,
# once in-process and once under RESTACT_ISOLATION=process:
#   (1) discovery advertises `put-null-removes`;
#   (2) `null` removes while the other members are set; the GET shows no member and no null;
#   (3) `null` for an absent property, and an all-`null` PUT on a free path (an empty owned object);
#   (4) authority exactly as for setting: no write -> 403, anonymous -> 401, a declared
#       write ACL -> 403, a set `final` property -> 409 property-final (an unset one is a
#       no-op), `$owner: null` -> 400, and a refused member refuses the whole PUT;
#   (5) `$policy: null` removes the policy (the default then applies) and needs a rewrite's authority;
#   (6) a removal survives a host restart over the same data directory.
#
# Phase B, the verb tier (feature `object-remove`): the obj-remove-probe wasm verb drives
# `object.remove` / `object.remove-at` over HTTP (verb_cells below). Phase C: the JS and Python
# runners' obj.remove / obj.removeAt (obj.remove_at) cells (runner_cells below).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy (restact#342)
JA='Content-Type: application/json'
command -v openssl >/dev/null 2>&1 || { echo "skip: needs openssl to mint JWTs"; exit 0; }
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init remove; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER=examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
SECRET="remove-test-secret-$$-padding-to-32-bytes"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
same() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; [ "$g" = "$w" ] && ok "$d" || bad "$d — wanted '$w', got '$g'"; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ));
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; test_host_kill_port; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

# start_host [KEY=VAL...] — a fresh data dir; KEEP_DATA=1 reuses the current one (a restart).
start_host() {
  stop_host
  if [ "${KEEP_DATA:-}" != 1 ]; then
    [ -n "$DATA" ] && rm -rf "$DATA"
    DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-remove.XXXXXX")"
  fi
  # ADR-0113: an authenticated host defaults to strict binding; these fixtures use absent objects, so pin implicit.
  env RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_PY_RUNNER_WASM="$PY_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

A=(-H "Authorization: Bearer $(mint alice)")
BOB=(-H "Authorization: Bearer $(mint bob)")

# The verb-tier cells (feature `object-remove`): obj-remove-probe is a wasm verb that runs a
# one-command-per-line script (set/get/rm/setat/getat/rmat/fail) through the object capability and
# answers one result line per command, `ERR:<code>:<message>` for a refused call. The JS and Python
# runners get their own cells when they expose obj.remove (phase C).
PROBE=examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm
run_probe() { # <who-header> <path> <script>
  curl -gs -X POST -H "$1" -H 'Content-Type: text/plain' --data-binary "$3" "$B/v1/$2:wrun"
}
want() { # <description> <wanted substring> <got>
  case "$3" in *"$2"*) ok "$1";; *) bad "$1 - wanted *$2*, got '$3'";; esac
}
etag_of() { curl -gsI "${@}" | tr -d '\r' | awk -F': ' 'tolower($1)=="etag"{print $2}'; }
verb_cells() {
  local p="$1" o other g c e1 e2 AH BH pol
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  pol='"$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}'
  body "[$p] discovery advertises object-remove" '"object-remove"' "$B/.well-known/restact"
  if [ ! -f "$PROBE" ]; then
    if [ -f examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm ]; then
      bad "[$p] $PROBE is not built although the other example verbs are (run scripts/build-examples.sh)"
    else echo "  (skip) verb-tier cells: example verbs not built"; fi
    return
  fi
  code "[$p] deploy the probe as $p/{id}:wrun" 201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$PROBE" "$B/v1/modules?verb=$p/%7Bid%7D:wrun&kind=action&exec=public&object=allow&$WALL"

  o="$p/v1"; other="$p/v1-other"
  code "[$p] seed $o" 201 -H "$AH" -X PUT -H "$JA" -d "{\"a\":\"1\",\"b\":\"2\",$pol}" "$B/v1/$o"
  code "[$p] seed $other" 201 -H "$AH" -X PUT -H "$JA" -d "{\"x\":\"1\",\"y\":\"2\",$pol}" "$B/v1/$other"
  g="$(run_probe "$BH" "$o" $'rm a\nget a\nget b')"
  want  "[$p] rm answers ok and the read sees it gone" $'ok\n<none>\n2' "$g"
  nbody "[$p] a is gone from the stored object" '"a"' -H "$AH" "$B/v1/$o"
  body  "[$p] b is untouched" '"b":"2"' -H "$AH" "$B/v1/$o"
  g="$(run_probe "$BH" "$o" 'rm nosuch')"
  want  "[$p] removing an unset property succeeds" 'ok' "$g"

  g="$(run_probe "$BH" "$o" "rmat $other x")"
  want  "[$p] rmat removes a property of another object" 'ok' "$g"
  nbody "[$p] x is gone from the other object" '"x"' -H "$AH" "$B/v1/$other"
  g="$(run_probe "$BH" "$o" "rmat $p/never-created x")"
  want  "[$p] rmat on a free path is not-found" 'ERR:not-found' "$g"
  code  "[$p] ...and creates nothing" 404 -H "$AH" "$B/v1/$p/never-created"
  g="$(run_probe "$BH" "$o" $'rm $policy\nrmat '"$other"' $owner')"
  want  "[$p] policy removal is refused to a verb" 'ERR:forbidden' "$g"
  body  "[$p] ...the stored policy is intact" '"write"' -H "$AH" "$B/v1/$o?meta=policy"

  # Authority: a reader without write is forbidden; a non-reader gets the free-path answer.
  code "[$p] seed $p/ro (public read, owner write)" 201 -H "$AH" -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/v1/$p/ro"
  code "[$p] seed $p/hidden (owner only)" 201 -H "$AH" -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/v1/$p/hidden"
  g="$(run_probe "$BH" "$o" "rmat $p/ro a")"
  want  "[$p] a reader without write is forbidden" 'ERR:forbidden' "$g"
  g="$(run_probe "$BH" "$o" "rmat $p/hidden a")"
  want  "[$p] a non-reader gets not-found" 'ERR:not-found' "$g"
  body  "[$p] ...nothing was removed from hidden" '"a":"1"' -H "$AH" "$B/v1/$p/hidden"
  body  "[$p] ...nor from ro" '"a":"1"' -H "$AH" "$B/v1/$p/ro"

  # Default level: a buffered remove is discarded on a trap, a foreign remove-at is not.
  code "[$p] seed $p/t1" 201 -H "$AH" -X PUT -H "$JA" -d "{\"a\":\"1\",$pol}" "$B/v1/$p/t1"
  code "[$p] seed $p/t2" 201 -H "$AH" -X PUT -H "$JA" -d "{\"a\":\"1\",$pol}" "$B/v1/$p/t2"
  c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H "$BH" -H 'Content-Type: text/plain' --data-binary $'rm a\nrmat '"$p/t2"$' a\nfail' "$B/v1/$p/t1:wrun")"
  case "$c" in 2??) bad "[$p] a script ending in fail must not answer success (got $c)";; *) ok "[$p] a script ending in fail is an error (HTTP $c)";; esac
  body  "[$p] the buffered bound remove was discarded" '"a":"1"' -H "$AH" "$B/v1/$p/t1"
  nbody "[$p] the foreign remove-at survived the trap" '"a"' -H "$AH" "$B/v1/$p/t2"

  # An effective removal is a change (the ETag moves), never a delete.
  e1="$(etag_of -H "$AH" "$B/v1/$o")"
  run_probe "$BH" "$o" 'rm b' >/dev/null
  e2="$(etag_of -H "$AH" "$B/v1/$o")"
  if [ -n "$e1" ] && [ "$e1" != "$e2" ]; then ok "[$p] an effective removal moves the ETag"; else bad "[$p] the ETag did not move ($e1 -> $e2)"; fi
  code "[$p] removing the last data member keeps the object" 200 -H "$AH" "$B/v1/$o"
}

# The runner-tier cells: a script verb takes "rm NAME" / "rmat PATH NAME" as its input and calls
# obj.remove / obj.removeAt (JS) or obj.remove / obj.remove_at (Python); a refusal is uncaught, so
# the HTTP answer carries its code.
JS_RM='function invoke(i){ var w = i.split(" "); if (w[0] === "rm") { obj.remove(w[1]); return "ok"; } obj.removeAt(w[1], w[2]); return "ok"; }'
PY_RM='def invoke(i):
    w = i.split(" ")
    if w[0] == "rm":
        obj.remove(w[1])
        return "ok"
    obj.remove_at(w[1], w[2])
    return "ok"'
runner_cells() { # <label> <js|py>
  local p="$1/$2" t="$2" lang runner src req AH BH pol o other
  if [ "$t" = js ]; then lang=text/javascript; runner="$JS_RUNNER"; src="$JS_RM"; req="${RESTACT_REQUIRE_JS:-0}"
  else lang=text/x-python; runner="$PY_RUNNER"; src="$PY_RM"; req="${RESTACT_REQUIRE_PY:-0}"; fi
  if [ ! -f "$runner" ]; then
    if [ "$req" = 1 ]; then bad "[$p] $runner missing but the $t tier is required (RESTACT_REQUIRE_JS / RESTACT_REQUIRE_PY)"
    else echo "  (skip) [$p] $t runner not built"; fi
    return
  fi
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  pol='"$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}'
  code "[$p] deploy the action $p/{id}:rm" 201 -H "$AH" -X POST -H "Content-Type: $lang" --data-binary "$src" "$B/v1/modules?verb=$p/%7Bid%7D:rm&kind=action&lang=$lang&exec=public&object=allow&$WALL"
  code "[$p] deploy the function $p/{id}:fn" 201 -H "$AH" -X POST -H "Content-Type: $lang" --data-binary "$src" "$B/v1/modules?verb=$p/%7Bid%7D:fn&kind=function&lang=$lang&exec=public&object=allow&$WALL"
  o="$p/o"; other="$p/other"
  code "[$p] seed $o" 201 -H "$AH" -X PUT -H "$JA" -d "{\"a\":\"1\",\"b\":\"2\",\"once\":\"v\",$pol}" "$B/v1/$o"
  code "[$p] seed $other" 201 -H "$AH" -X PUT -H "$JA" -d "{\"x\":\"1\",\"y\":\"2\",$pol}" "$B/v1/$other"
  code "[$p] seed $p/hidden (owner only)" 201 -H "$AH" -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/v1/$p/hidden"
  code "[$p] declare once final" 204 -H "$AH" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"once","final":true,"acl":{"read":["public"],"write":["public"]}}]}' "$B/v1/$p/%7Bid%7D:rm/props"

  same  "[$p] remove of a set property answers ok" 'ok' -H "$BH" -X POST -d 'rm a' "$B/v1/$o:rm"
  nbody "[$p] ...and a later GET shows it gone" '"a"' -H "$AH" "$B/v1/$o"
  body  "[$p] ...b is untouched" '"b":"2"' -H "$AH" "$B/v1/$o"
  same  "[$p] remove-at of a foreign object answers ok" 'ok' -H "$BH" -X POST -d "rmat $other x" "$B/v1/$o:rm"
  nbody "[$p] ...x is gone from the other object" '"x"' -H "$AH" "$B/v1/$other"
  body  "[$p] ...y is untouched" '"y":"2"' -H "$AH" "$B/v1/$other"
  code  "[$p] a non-reader's remove-at is not-found" 404 -H "$BH" -X POST -d "rmat $p/hidden a" "$B/v1/$o:rm"
  body  "[$p] ...named not-found" '"restact_code":"not-found"' -H "$BH" -X POST -d "rmat $p/hidden a" "$B/v1/$o:rm"
  body  "[$p] ...nothing was removed from hidden" '"a":"1"' -H "$AH" "$B/v1/$p/hidden"
  body  "[$p] a function verb is forbidden-side-effect" 'forbidden-side-effect' -H "$BH" -X GET "$B/v1/$o:fn?input=rm%20b"
  body  "[$p] ...and b survived" '"b":"2"' -H "$AH" "$B/v1/$o"
  body  "[$p] a set final property is property-final" 'property-final' -H "$BH" -X POST -d 'rm once' "$B/v1/$o:rm"
  body  "[$p] ...and it is still set" '"once":"v"' -H "$AH" "$B/v1/$o"
}

# The data-plane cells. $1 is a label; paths are namespaced by it so the two backends do not collide.
matrix() {
  local p="$1" o
  body "[$p] discovery advertises put-null-removes" '"put-null-removes"' "$B/.well-known/restact"

  o="$p/basic"
  code "[$p] seed $o" 201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1","b":"2","c":"3"}' "$B/v1/$o"
  code "[$p] PUT {a:9,b:null} -> 204" 204 "${A[@]}" -X PUT -H "$JA" -d '{"a":"9","b":null}' "$B/v1/$o"
  body  "[$p] a was set"            '"a":"9"' "${A[@]}" "$B/v1/$o"
  body  "[$p] c is untouched"       '"c":"3"' "${A[@]}" "$B/v1/$o"
  nbody "[$p] b is gone"            '"b"'     "${A[@]}" "$B/v1/$o"
  nbody "[$p] no null on the wire"  'null'    "${A[@]}" "$B/v1/$o"

  code "[$p] null for an absent property -> 204" 204 "${A[@]}" -X PUT -H "$JA" -d '{"nope":null}' "$B/v1/$o"
  body "[$p] ...and the object is unchanged" '"c":"3"' "${A[@]}" "$B/v1/$o"

  o="$p/allnull"
  code "[$p] all-null PUT on a free path -> 201" 201 "${A[@]}" -X PUT -H "$JA" -d '{"a":null,"b":null}' "$B/v1/$o"
  code "[$p] ...creates a readable object" 200 "${A[@]}" "$B/v1/$o"
  code "[$p] ...owned by alice: bob may not write it" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"z":"1"}' "$B/v1/$o"

  o="$p/last"
  code "[$p] seed $o" 201 "${A[@]}" -X PUT -H "$JA" -d '{"only":"1"}' "$B/v1/$o"
  code "[$p] remove the last member -> 204" 204 "${A[@]}" -X PUT -H "$JA" -d '{"only":null}' "$B/v1/$o"
  code "[$p] the object is still readable" 200 "${A[@]}" "$B/v1/$o"

  o="$p/auth"
  code "[$p] seed $o (public read, owner write)" 201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1","b":"2","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/v1/$o"
  code "[$p] control: bob's set is refused" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"b":"x"}' "$B/v1/$o"
  code "[$p] bob's removal is refused" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"b":null}' "$B/v1/$o"
  code "[$p] an anonymous removal is refused (M3)" 401 -X PUT -H "$JA" -d '{"b":null}' "$B/v1/$o"
  body "[$p] b is still there" '"b":"2"' "${A[@]}" "$B/v1/$o"

  o="$p/owner"
  code "[$p] seed $o" 201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1"}' "$B/v1/$o"
  code "[$p] \$owner null -> 400" 400 "${A[@]}" -X PUT -H "$JA" -d '{"a":null,"$owner":null}' "$B/v1/$o"
  body "[$p] a refused PUT removed nothing" '"a":"1"' "${A[@]}" "$B/v1/$o"

  # Declared properties: a write ACL and a final property, through a JS verb's props.
  if [ -f "$JS_RUNNER" ]; then
    o="$p/decl1"
    code "[$p] seed $o" 201 "${A[@]}" -X PUT -H "$JA" -d '{"locked":"x","once":"v","open":"y","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}' "$B/v1/$o"
    code "[$p] seed $p/decl2" 201 "${A[@]}" -X PUT -H "$JA" -d '{"k":"1"}' "$B/v1/$p/decl2"
    code "[$p] deploy $p/{id}:decl" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "ok"; }' "$B/v1/modules?verb=$p/%7Bid%7D:decl&kind=action&lang=text/javascript&exec=public&$WALL"
    code "[$p] declare locked (write: nobody) and once (final)" 204 "${A[@]}" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"locked","acl":{"read":["public"],"write":["sub:nobody"]}},{"name":"once","final":true,"acl":{"read":["public"],"write":["public"]}}]}' "$B/v1/$p/%7Bid%7D:decl/props"
    o="$p/decl1"
    code "[$p] control: a set of the locked property is refused" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"locked":"z"}' "$B/v1/$o"
    code "[$p] removing the locked property is refused" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"locked":null}' "$B/v1/$o"
    code "[$p] control: a second set of the final property is 409" 409 "${BOB[@]}" -X PUT -H "$JA" -d '{"once":"w"}' "$B/v1/$o"
    code "[$p] removing the set final property is 409" 409 "${BOB[@]}" -X PUT -H "$JA" -d '{"once":null}' "$B/v1/$o"
    body "[$p] ...named property-final" 'property-final' "${BOB[@]}" -X PUT -H "$JA" -d '{"once":null}' "$B/v1/$o"
    code "[$p] a refused member refuses the whole PUT" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"open":null,"locked":null}' "$B/v1/$o"
    body "[$p] ...so open is still there" '"open":"y"' "${A[@]}" "$B/v1/$o"
    o="$p/decl2"
    code "[$p] removing an unset final property is a no-op" 204 "${A[@]}" -X PUT -H "$JA" -d '{"once":null}' "$B/v1/$o"
    code "[$p] ...and it can still be set once" 204 "${A[@]}" -X PUT -H "$JA" -d '{"once":"first"}' "$B/v1/$o"
  else
    # RESTACT_REQUIRE_JS=1 (CI) turns a missing runner into a failure, not a skip.
    if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then bad "[$p] JS runner missing ($JS_RUNNER) but RESTACT_REQUIRE_JS=1: build it with scripts/build-js-runner.sh"
    else echo "  (skip) final/ACL cells: js-runner not built"; fi
  fi

  o="$p/pol"
  code "[$p] seed $o owner-only" 201 "${A[@]}" -X PUT -H "$JA" -d '{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/v1/$o"
  code "[$p] control: an anonymous read is hidden" 404 "$B/v1/$o"
  code "[$p] bob (a non-reader) gets the free-path answer" 404 "${BOB[@]}" -X PUT -H "$JA" -d '{"$policy":null}' "$B/v1/$o"
  o2="$p/pol-pub"
  code "[$p] seed $o2 public-read, owner-write" 201 "${A[@]}" -X PUT -H "$JA" -d '{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/v1/$o2"
  code "[$p] bob (a reader) may not remove the policy" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"$policy":null}' "$B/v1/$o2"
  code "[$p] \$policy null by the owner -> 204" 204 "${A[@]}" -X PUT -H "$JA" -d '{"$policy":null}' "$B/v1/$o"
  code "[$p] the default (public read) now applies" 200 "$B/v1/$o"

  # ADR-0148 cell 3 (restact#252): a `$policy` removal changes the object's ETag, and the
  # same removal guarded by the pre-removal tag is refused with nothing written.
  local o3="$p/pol-etag" t0 t1 t2
  P1='{"read":["public"],"write":["owner"],"delete":["owner"]}'
  P2='{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}'
  code "[$p] seed $o3 with a policy" 201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1","$policy":'"$P1"'}' "$B/v1/$o3"
  t0="$(etag_of "${A[@]}" "$B/v1/$o3")"
  [ -n "$t0" ] && ok "[$p] $o3 carries an ETag" || bad "[$p] $o3 carries no ETag"
  code "[$p] rewrite the policy (stales the tag)" 204 "${A[@]}" -X PUT -H "$JA" -d '{"$policy":'"$P2"'}' "$B/v1/$o3"
  code "[$p] ADR-0148: \$policy null with the pre-rewrite tag -> 412" 412 "${A[@]}" -X PUT -H "$JA" -H "If-Match: $t0" -d '{"$policy":null}' "$B/v1/$o3"
  body "[$p] ADR-0148: the refused removal left the policy" 'sub:bob' "${A[@]}" "$B/v1/$o3?meta=policy&raw=1"
  t1="$(etag_of "${A[@]}" "$B/v1/$o3")"
  code "[$p] \$policy null with the current tag -> 204" 204 "${A[@]}" -X PUT -H "$JA" -H "If-Match: $t1" -d '{"$policy":null}' "$B/v1/$o3"
  t2="$(etag_of "${A[@]}" "$B/v1/$o3")"
  [ -n "$t2" ] && [ "$t2" != "$t1" ] && ok "[$p] ADR-0148: removing the policy changed the ETag" || bad "[$p] ADR-0148: ETag unchanged by a \$policy removal ($t1 -> $t2)"

  verb_cells "$p"
  runner_cells "$p" js
  runner_cells "$p" py
}

say "In-process backend"
start_host || exit 1
matrix "inproc"

say "A removal survives a restart over the same data directory"
code "seed persist/p" 201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1","b":"2"}' "$B/v1/persist/p"
code "remove b" 204 "${A[@]}" -X PUT -H "$JA" -d '{"b":null}' "$B/v1/persist/p"
KEEP_DATA=1 start_host || exit 1
body  "a is still there after the restart" '"a":"1"' "${A[@]}" "$B/v1/persist/p"
nbody "b is still gone after the restart" '"b"'     "${A[@]}" "$B/v1/persist/p"

say "Under process isolation"
start_host RESTACT_ISOLATION=process || exit 1
matrix "isolation"

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
