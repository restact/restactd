#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Object-data parity: a verb's `object` capability sees the same data and enforces the same
# rules as the data plane and as its own commit. Starts its own host (HS256 auth) and asserts,
# on the in-process backend and again under process isolation (the capability runs in the
# worker over the same store), each with the default and the atomic-invocation consistency:
#   (1) a bound `set` whose later member is gated by `prop:<earlier member>` is refused AT THE
#       CALL when the stored state does not admit it, instead of succeeding and being dropped
#       at commit; the stored editor is admitted (control);
#   (2) a bound `get` of a member that only ANOTHER verb declares `inherit` returns the
#       holder's value the data plane shows, and never an owner-only holder member;
#   (3) (in-process only: the request context does not cross to the worker) a `ui+json` verb that reads an inherited value names the holder that supplied it
#       (and only that one) in `Restact-Read-Set`;
#   (6) an object whose stored `$owner` is not a string, or whose own `$policy` is unparseable (a store edit made
#       with the host stopped), or an object with no `$owner` and an unparseable own `$policy`, fails closed
#       with 503 / `unavailable` on the JSON PUT (control), the binary PUT, and a verb's bound `set` and
#       `remove`, never a landed write or a `not-found`. No secrets mount is
#       configured here; that path is covered by the host's unit tests;
#   (7) a declared `default` is read only for an `inherit` instance member with no stored value: a
#       non-inherit member and a `shared` member read absent on the bound `get` and on `get-at`, and the
#       data plane agrees (ADR-0040);
#   (8) an absent object (none of its own data) yields no inherited value and no declared default on the bound `get`,
#       `get-at` and the data plane (404) alike; the verb's own buffered write makes it exist (restact#539).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; BLOB=; run_dir_init object-parity; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
UIJSON=application/vnd.restact.ui%2Bjson

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
exact_body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; [ "$g" = "$w" ] && ok "$d" || bad "$d — wanted '$w', got '$g'"; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; [ -n "$BLOB" ] && rm -f "$BLOB"; run_dir_finish "$rc"; }
trap cleanup EXIT

command -v openssl >/dev/null 2>&1 || { echo "skip: needs openssl to mint JWTs"; exit 0; }
SECRET="object-parity-test-secret-$$-padding-to-32-bytes"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ));
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }

start_host() {
  stop_host
  curl -sf "$B/healthz" >/dev/null 2>&1 && { bad "something already answers on $B; refusing to reuse it"; return 1; }
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-object-parity.XXXXXX")"
  # An authenticated host defaults to strict binding; the fixtures deploy onto absent objects, so pin implicit.
  env RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" \
      RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
[ -f "$JS_RUNNER" ] || { echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0; }

# deploy <token> <route> <kind> <source> <props-json> [extra query]
deploy() {
  local tok="$1" route="$2" kind="$3" src="$4" props="$5" extra="${6:-}"
  code "deploy $route" 201 -H "Authorization: Bearer $tok" -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$src" "$B/v1/modules?verb=$route&kind=$kind&exec=public&lang=text/javascript&$WALL$extra"
  code "declare $route props" 204 -H "Authorization: Bearer $tok" -X PUT -H 'Content-Type: application/json' \
    --data "{\"dataProperties\":$props}" "$B/v1/$route/props"
}

P448='[{"name":"editor","acl":{"read":["public"],"write":["public"]}},{"name":"doc","acl":{"read":["public"],"write":["prop:editor"]}}]'
TWO='function invoke(i){ var out=[]; if (String(i)!=="solo") { try { obj.set("editor","bob"); out.push("editor:ok"); } catch(e){ out.push("editor:refused"); } }
  try { obj.set("doc", String(i)==="solo" ? "by-alice" : "x"); out.push("doc:ok"); } catch(e){ out.push("doc:refused"); } return out.join(","); }'
P451='[{"name":"sec","inherit":true,"acl":{"read":["owner"],"write":["owner"]}},{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]'
RD='function invoke(i){ return String(obj.get("sec"))+"|"+String(obj.get("pub")); }'
RW='function invoke(i){ obj.set("rwnote","1"); return String(obj.get("pub")); }'
PPUB='[{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]'
VIEW='function invoke(i){ return JSON.stringify({v: obj.get("pub")}); }'

matrix() {
  local p="$1" A B_ AH BH
  A="$(mint alice)"; B_="$(mint bob)"
  AH=(-H "Authorization: Bearer $A"); BH=(-H "Authorization: Bearer $B_")
  local J=(-H 'Content-Type: application/json')

  say "[$p] (1) call-time prop: check agrees with the commit"
  deploy "$A" "dd:decl" action 'function invoke(i){ return "d"; }' "$P448"
  code "[$p] alice seeds dd/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"editor":"alice","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}' "$B/v1/dd/1"
  code "[$p] alice seeds dd/1 doc" 204 "${AH[@]}" -X PUT "${J[@]}" --data '{"doc":"orig"}' "$B/v1/dd/1"
  deploy "$A" 'dd/{id}:two' action "$TWO" "$P448"
  # One invocation only: its editor write lands, so a second would legitimately admit doc.
  local R; R="$(curl -gs "${BH[@]}" -X POST "$B/v1/dd/1:two")"
  case "$R" in *editor:ok*) ok "[$p] bob may set editor";; *) bad "[$p] bob may set editor — got '$R'";; esac
  case "$R" in *doc:refused*) ok "[$p] the guest is refused on doc at the call";; *) bad "[$p] the guest was not refused on doc — got '$R'";; esac
  body  "[$p] doc did not land" '"doc":"orig"' "${AH[@]}" "$B/v1/dd/1"
  code "[$p] alice seeds dd/3" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"editor":"alice","$policy":{"write":["public"]}}' "$B/v1/dd/3"
  code "[$p] alice seeds dd/3 doc" 204 "${AH[@]}" -X PUT "${J[@]}" --data '{"doc":"orig"}' "$B/v1/dd/3"
  body  "[$p] control: the stored editor sets doc" 'doc:ok' "${AH[@]}" -X POST --data solo "$B/v1/dd/3:two"
  body  "[$p] control: and it landed" 'by-alice' "${AH[@]}" "$B/v1/dd/3"

  say "[$p] (2) bound get inherits a member only another verb declares"
  deploy "$A" "ih:decl" action 'function invoke(i){ return "d"; }' "$P451"
  code "[$p] alice seeds the holder ih" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"sec":"S3CRET","pub":"OPEN"}' "$B/v1/ih"
  deploy "$A" 'ih/{id}:rd' action "$RD" '[{"name":"unrelated"}]'
  code "[$p] alice seeds the child ih/7" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"1"}' "$B/v1/ih/7"
  body  "[$p] vacuity: the data plane shows bob the public inherited value" 'OPEN' "${BH[@]}" "$B/v1/ih/7"
  body  "[$p] bob's bound get inherits the public member (existing child)" 'OPEN' "${BH[@]}" -X POST "$B/v1/ih/7:rd"
  # An absent child inherits nothing (restact#539); the verb must have run (200), so the negatives are not vacuous.
  code  "[$p] bob's verb on the absent child runs" 200 "${BH[@]}" -X POST "$B/v1/ih/8:rd"
  nbody "[$p] bob's bound get on an absent child inherits nothing" 'OPEN' "${BH[@]}" -X POST "$B/v1/ih/8:rd"
  nbody "[$p] alice's bound get on an absent child inherits nothing" 'S3CRET' "${AH[@]}" -X POST "$B/v1/ih/8:rd"
  code  "[$p] the data plane reads the absent child as 404" 404 "${BH[@]}" "$B/v1/ih/8"
  # Read-your-writes: the verb's own set makes ih/9 exist for the rest of the invocation.
  deploy "$A" 'ih/{id}:rw' action "$RW" '[{"name":"rwnote"}]'
  body  "[$p] after its own set, bob's bound get inherits the public member" 'OPEN' "${BH[@]}" -X POST "$B/v1/ih/9:rw"
  body  "[$p] the committed child shows the inherited value" 'OPEN' "${BH[@]}" "$B/v1/ih/9"
  nbody "[$p] bob never reads the owner-only holder member" 'S3CRET' "${BH[@]}" -X POST "$B/v1/ih/7:rd"
  body  "[$p] alice reads the owner-only holder member" 'S3CRET' "${AH[@]}" -X POST "$B/v1/ih/7:rd"

  # The read set does not cross to the isolation worker (request.rs), so this leg is in-process only.
  case "$p" in isolation/*) return;; esac
  say "[$p] (3) the read set names the holder of an inherited value"
  deploy "$A" "rs:decl" action 'function invoke(i){ return "d"; }' "$PPUB"
  code "[$p] rs holds FAR"        201 "${AH[@]}" -X PUT "${J[@]}" --data '{"pub":"FAR"}'  "$B/v1/rs"
  code "[$p] rs/m holds NEAR"     201 "${AH[@]}" -X PUT "${J[@]}" --data '{"pub":"NEAR"}' "$B/v1/rs/m"
  code "[$p] rs/m/c holds no pub" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"1"}'      "$B/v1/rs/m/c"
  deploy "$A" 'rs/m/c:view' function "$VIEW" "$PPUB" "&produces=$UIJSON"
  local hdrs rs
  hdrs="$(curl -gs -D - -o /dev/null "${AH[@]}" "$B/v1/rs/m/c:view")"
  rs="$(printf '%s' "$hdrs" | tr -d '\r' | sed -n 's/^[Rr]estact-[Rr]ead-[Ss]et: //p')"
  [ -n "$rs" ] && ok "[$p] the ui+json response carries a read set ($rs)" || bad "[$p] no Restact-Read-Set header: $hdrs"
  case ", $rs," in *", rs/m/c,"*) ok "[$p] the bound object is recorded";; *) bad "[$p] bound object missing from '$rs'";; esac
  case ", $rs," in *", rs/m,"*) ok "[$p] the holder that supplied the value is recorded";; *) bad "[$p] holder rs/m missing from '$rs'";; esac
  case ", $rs," in *", rs,"*) bad "[$p] a farther ancestor is recorded: '$rs'";; *) ok "[$p] only the supplying holder is recorded";; esac
}


# ---- (4) typed property values (ADR-0136, #816) -------------------------------------------------
#
# PROBE EXTENSION (examples/obj-probe, the Rust component; implemented by dispatch 2 of #816). The probe's
# existing `set`/`get`/`getat`/`setat` stay TEXT-only (`set k 5` stores the string "5"). The cells below
# need these new commands, all in the same `<cmd> <args...>` payload language:
#   setj   <key> <json>                     object::set(key, property-value::json(<json>))              -> ok
#   setatj <path> <key> <json>              object::set-at(path, key, json(<json>))                      -> ok
#   gett   <key>                            object::get(key), rendered "text:<s>" | "json:<canonical>" | "<none>"
#   getatt <path> <key>                     object::get-at, rendered the same way
#   cas    <path> <key> <new-json> <exp>    object::set-at-if(path, key, json(<new-json>), <exp>)        -> ok
#            <exp> is "-" (none: iff absent), "t:<text>" (property-value::text) or "j:<json>" (::json)
#   qry    <prefix> <order_by|-> <desc 0|1> <limit>
#                                           object::query, one line per row:
#                                           "<path> ov=<kind>:<text> <key>=<kind>:<text>,<key>=<kind>:<text>"
#                                           (kind is text|json; json text is the canonical form)
# The payload is `cmd args` split on single spaces, so JSON arguments carry no spaces.
PROBE=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
probe_build() {
  if guests_prebuilt; then require_guest "$PROBE" || exit 2; ok "obj-probe prebuilt"; return; fi
  GUEST_BUILD_LOG="$RUN_DIR/restact-probe-build.log" build_guest component obj-probe \
    && ok "obj-probe builds against the typed WIT" \
    || bad "obj-probe does not build (see $RUN_DIR/restact-probe-build.log)"
}

# The ceiling cells' verb: {"k":..,"n":..} sets an array of n small objects, with "path" on that object (it needs more fuel than the default).
TBIG='function invoke(i){ var o=JSON.parse(i), v=new Array(o.n).fill({a:0}); if (o.path) { obj.setAt(o.path, o.k, v); } else { obj.set(o.k, v); } return "ok"; }'

# One JS verb drives every JS cell: input is {"op":..,"k":..,"v":..,"path":..,"exp":..}.
TJ='function invoke(i){ var o=JSON.parse(i);
  if (o.op==="get"){ var v=obj.get(o.k); return JSON.stringify({t:(v===null||v===undefined)?"none":typeof v, arr:Array.isArray(v), v:(v===undefined?null:v)}); }
  if (o.op==="set"){ obj.set(o.k, o.v); return "ok"; }
  if (o.op==="setat"){ obj.setAt(o.path, o.k, o.v); return "ok"; }
  if (o.op==="setundef"){ obj.set(o.k, undefined); return "ok"; }
  if (o.op==="setnull"){ obj.set(o.k, null); return "ok"; }
  if (o.op==="cas"){ obj.setAtIf(o.path, o.k, o.v, Object.prototype.hasOwnProperty.call(o,"exp") ? o.exp : null); return "ok"; }
  return "?"; }'

typed_matrix() {
  local p="$1" A; A="$(mint alice)"
  local AH=(-H "Authorization: Bearer $A") J=(-H 'Content-Type: application/json')
  local cas_ok=1; case "$p" in */atomic-invocation) cas_ok=0 ;; esac
  say "[$p] (4) typed property values: the Rust probe"
  probe_build
  code "[$p] deploy tp/{id}:probe" 201 "${AH[@]}" -X POST --data-binary @"$PROBE" "$B/v1/modules?verb=tp/{id}:probe&kind=action&exec=public&$WALL"
  code "[$p] alice seeds tp/1 with typed members" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"n":5,"s":"5","o":{"z":1,"a":2}}' "$B/v1/tp/1"
  pr() { curl -gs "${AH[@]}" -X POST --data-binary "$1" "$B/v1/tp/1:probe"; }
  prcode() { local d="$1" w="$2" in="$3"; code "$d" "$w" "${AH[@]}" -X POST --data-binary "$in" "$B/v1/tp/1:probe"; }
  exp1() { local d="$1" w="$2" in="$3" g; g="$(pr "$in")"; [ "$g" = "$w" ] && ok "$d" || bad "$d — wanted '$w', got '$g'"; }
  exp1 "[$p] get of a stored number is json:5, not text" 'json:5' 'gett n'
  exp1 "[$p] get of a stored string \"5\" is text:5" 'text:5' 'gett s'
  exp1 "[$p] get of a stored object is canonical json (sorted keys)" 'json:{"a":2,"z":1}' 'gett o'
  exp1 "[$p] get of an absent member is none" '<none>' 'gett nope'
  exp1 "[$p] get-at of a stored number is json:5" 'json:5' 'getatt tp/1 n'
  exp1 "[$p] set of a json number is ok" 'ok' 'setj k2 5'
  body "[$p] and the data plane shows it typed" '"k2":5' "${AH[@]}" "$B/v1/tp/1"
  exp1 "[$p] set-at of a json object is ok" 'ok' 'setatj tp/1 k3 {"a":[1]}'
  body "[$p] and the data plane shows it typed" '"k3":{"a":[1]}' "${AH[@]}" "$B/v1/tp/1"
  exp1 "[$p] the probe's text set of 5 stores the STRING (D7: a string stays a string)" 'ok' 'set k4 5'
  body "[$p] and the data plane shows a quoted string" '"k4":"5"' "${AH[@]}" "$B/v1/tp/1"
  exp1 "[$p] a json payload that parses to a string is stored as that string" 'ok' 'setj k5 "abc"'
  exp1 "[$p] and reads back as text (one stored form)" 'text:abc' 'gett k5'
  prcode "[$p] set of json null is refused 422" 422 'setj kn null'
  body   "[$p] the refusal names invalid-input" 'invalid-input' "${AH[@]}" -X POST --data-binary 'setj kn null' "$B/v1/tp/1:probe"
  nbody  "[$p] and nothing was stored under it" '"kn"' "${AH[@]}" "$B/v1/tp/1"
  prcode "[$p] set of malformed json is refused 422" 422 'setj kb {oops'
  if [ "$cas_ok" = 1 ]; then  # set-at-if is refused 501 unsupported-consistency at atomic-invocation (ADR-0061)
    exp1 "[$p] set-at-if with a typed expected matches the canonical form" 'ok' 'cas tp/1 n 6 j:5'
    body "[$p] and the swap landed typed" '"n":6' "${AH[@]}" "$B/v1/tp/1"
    prcode "[$p] a TEXT expected never matches a number (412)" 412 'cas tp/1 n 7 t:6'
    body   "[$p] and the number is unchanged" '"n":6' "${AH[@]}" "$B/v1/tp/1"
    prcode "[$p] a JSON expected never matches a stored string (412)" 412 'cas tp/1 s 9 j:5'
    exp1 "[$p] a text expected matches the stored string" 'ok' 'cas tp/1 s 9 t:5'
    body "[$p] and the new json value landed" '"s":9' "${AH[@]}" "$B/v1/tp/1"
    exp1 "[$p] an object expected matches canonically (key order and whitespace are irrelevant)" 'ok' 'cas tp/1 o 1 j:{"z":1,"a":2}'
    prcode "[$p] expected none on a present member is 412" 412 'cas tp/1 n 1 -'
    exp1 "[$p] expected none on an absent member creates it" 'ok' 'cas tp/1 fresh 1 -'
  fi

  say "[$p] (4) typed property values: the JavaScript tier"
  code "[$p] deploy ty/{id}:js" 201 "${AH[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$TJ" "$B/v1/modules?verb=ty/{id}:js&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] alice seeds ty/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"n":5,"s":"abc","sn":"5","o":{"a":[1]},"b":true,"z":{"z":1,"a":2}}' "$B/v1/ty/1"
  js() { curl -gs "${AH[@]}" -X POST --data "$1" "$B/v1/ty/1:js"; }
  jbody()  { local d="$1" w="$2" in="$3" g; g="$(js "$in")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
  jcode()  { code "$1" "$2" "${AH[@]}" -X POST --data "$3" "$B/v1/ty/1:js"; }
  jbody "[$p] js obj.get of a number is a number" '{"t":"number","arr":false,"v":5}' '{"op":"get","k":"n"}'
  jbody "[$p] js obj.get of a string is a string" '{"t":"string","arr":false,"v":"abc"}' '{"op":"get","k":"s"}'
  jbody "[$p] js obj.get of the string \"5\" stays a string" '{"t":"string","arr":false,"v":"5"}' '{"op":"get","k":"sn"}'
  jbody "[$p] js obj.get of a boolean is a boolean" '{"t":"boolean","arr":false,"v":true}' '{"op":"get","k":"b"}'
  jbody "[$p] js obj.get of an object is the parsed object" '{"t":"object","arr":false,"v":{"a":[1]}}' '{"op":"get","k":"o"}'
  jbody "[$p] js obj.get of an absent member is none" '"t":"none"' '{"op":"get","k":"nope"}'
  jbody "[$p] js obj.set(k, 5) is ok" 'ok' '{"op":"set","k":"n2","v":5}'
  body  "[$p] and the data plane shows the number" '"n2":5' "${AH[@]}" "$B/v1/ty/1"
  jbody "[$p] js obj.set(k, {a:[1]}) is ok" 'ok' '{"op":"set","k":"o2","v":{"a":[1]}}'
  body  "[$p] and the data plane shows the object" '"o2":{"a":[1]}' "${AH[@]}" "$B/v1/ty/1"
  jbody "[$p] js obj.set(k, \"5\") is ok" 'ok' '{"op":"set","k":"s2","v":"5"}'
  body  "[$p] and the data plane shows a quoted string" '"s2":"5"' "${AH[@]}" "$B/v1/ty/1"
  jbody "[$p] js obj.set(k, true) is ok" 'ok' '{"op":"set","k":"b2","v":true}'
  body  "[$p] and the data plane shows the boolean" '"b2":true' "${AH[@]}" "$B/v1/ty/1"
  jcode "[$p] js obj.set(k, undefined) is refused 422" 422 '{"op":"setundef","k":"u"}'
  body  "[$p] and it names invalid-input" 'invalid-input' "${AH[@]}" -X POST --data '{"op":"setundef","k":"u"}' "$B/v1/ty/1:js"
  jcode "[$p] js obj.set(k, null) is refused 422" 422 '{"op":"setnull","k":"nl"}'
  body  "[$p] and it names invalid-input" 'invalid-input' "${AH[@]}" -X POST --data '{"op":"setnull","k":"nl"}' "$B/v1/ty/1:js"
  nbody "[$p] and neither stored a member" '"nl"' "${AH[@]}" "$B/v1/ty/1"
  if [ "$cas_ok" = 1 ]; then  # set-at-if is refused 501 unsupported-consistency at atomic-invocation (ADR-0061)
    jbody "[$p] js setAtIf with an object expected matches canonically (reordered keys)" 'ok' '{"op":"cas","path":"ty/1","k":"z","v":{"w":0},"exp":{"a":2,"z":1}}'
    body  "[$p] and the swap landed" '"z":{"w":0}' "${AH[@]}" "$B/v1/ty/1"
    jcode "[$p] js setAtIf with the STRING \"5\" never matches the number 5 (412)" 412 '{"op":"cas","path":"ty/1","k":"n","v":6,"exp":"5"}'
    jbody "[$p] js setAtIf with the number 5 matches the number 5" 'ok' '{"op":"cas","path":"ty/1","k":"n","v":6,"exp":5}'
    body  "[$p] and the number landed" '"n":6' "${AH[@]}" "$B/v1/ty/1"
    jcode "[$p] js setAtIf with a number expected never matches the string \"abc\" (412)" 412 '{"op":"cas","path":"ty/1","k":"s","v":"x","exp":5}'
  fi
  # ---- (5) U+0000 is refused on every write surface (restactd#863) ------------------------------
  # PostgreSQL cannot hold U+0000, so the host refuses it everywhere: a verb's `set`/`set-at` value or
  # name answers 422 invalid-input (the verb propagates the call's refusal) and stores nothing. Before the
  # fix the call answered 200 and PostgreSQL silently dropped the write. At atomic-invocation the foreign
  # `set-at` takes the buffered path. Controls: other control characters and the six-character text
  # \u0000 (backslash, u, 0000) are NOT refused.
  say "[$p] (5) U+0000 refused at the verb tier (#863)"
  code "[$p] alice seeds tp/2 (a foreign object)" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"1"}' "$B/v1/tp/2"
  # A raw 0x00 byte cannot live in a bash string: printf pipes it to curl.
  pnul() { local d="$1" in="$2" out; out="$(printf "$in" | curl -gs -w '\n%{http_code}' "${AH[@]}" -X POST --data-binary @- "$B/v1/tp/1:probe")"
    case "$out" in *$'\n'422) case "$out" in *invalid-input*) ok "$d";; *) bad "$d — 422 without invalid-input: '$out'";; esac;; *) bad "$d — wanted 422, got '$out'";; esac; }
  pnul "[$p] probe set of a raw NUL value is refused 422 invalid-input" 'set kz a\0b'
  pnul "[$p] probe setj of a \\u0000 string is refused 422 invalid-input" 'setj kz "a\\u0000b"'
  pnul "[$p] probe set of a NUL member name is refused 422 invalid-input" 'set a\0b 1'
  pnul "[$p] probe setj of a NUL member name is refused 422 invalid-input" 'setj a\0b 1'
  pnul "[$p] probe set-at of a NUL value on a foreign object is refused" 'setat tp/2 kz a\0b'
  pnul "[$p] probe set-at-json of a NUL value on a foreign object is refused" 'setatj tp/2 kz "a\\u0000b"'
  pnul "[$p] probe set-at of a NUL member name on a foreign object is refused" 'setat tp/2 a\0b 1'
  for o in tp/1 tp/2; do
    nbody "[$p] nothing named kz was stored on $o" '"kz"' "${AH[@]}" "$B/v1/$o"
    nbody "[$p] no U+0000 reached the store on $o" '\u0000' "${AH[@]}" "$B/v1/$o"
  done
  jnul() { local d="$1" in="$2" out; out="$(curl -gs -w '\n%{http_code}' "${AH[@]}" -X POST --data "$in" "$B/v1/ty/1:js")"
    case "$out" in *$'\n'422) case "$out" in *invalid-input*) ok "$d";; *) bad "$d — 422 without invalid-input: '$out'";; esac;; *) bad "$d — wanted 422, got '$out'";; esac; }
  jnul "[$p] js obj.set of a NUL value is refused 422 invalid-input" '{"op":"set","k":"z","v":"a\u0000b"}'
  jnul "[$p] js obj.set of a NUL member name is refused 422 invalid-input" '{"op":"set","k":"a\u0000b","v":1}'
  jnul "[$p] js obj.set of a nested NUL value is refused" '{"op":"set","k":"z","v":{"a":["\u0000"]}}'
  jnul "[$p] js obj.setAt of a NUL value on a foreign object is refused" '{"op":"setat","path":"tp/2","k":"z","v":"a\u0000b"}'
  jnul "[$p] js obj.setAt of a NUL member name on a foreign object is refused" '{"op":"setat","path":"tp/2","k":"a\u0000b","v":1}'
  nbody "[$p] nothing named z was stored by the refused js calls" '"z":"a' "${AH[@]}" "$B/v1/ty/1"
  nbody "[$p] no U+0000 reached ty/1" '\u0000' "${AH[@]}" "$B/v1/ty/1"
  nbody "[$p] no U+0000 reached tp/2" '\u0000' "${AH[@]}" "$B/v1/tp/2"
  # Controls: these must keep working (they also prove the verbs above are live).
  exp1 "[$p] control: a U+0001 value is accepted" 'ok' 'setj kc "a\u0001b"'
  exp1 "[$p] control: the text backslash-u0000 (no NUL) is accepted" 'ok' 'setj kd "a\\u0000b"'
  body "[$p] control: and it reads back as backslash-u0000 text" '"kd":"a\\u0000b"' "${AH[@]}" "$B/v1/tp/1"
  jbody "[$p] control: js obj.set of the text backslash-u0000 is accepted" 'ok' '{"op":"set","k":"zc","v":"a\\u0000b"}'
  # A JSON document holds at most 65536 non-empty objects (and about a million values in all), and a stored object's own
  # property map is one of them: a verb's `set`/`set-at`/`set-at-if` of 65537 answers 422 invalid-input and stores nothing, in the
  # Rust probe and the JavaScript tier, and the properties of one object count together. Controls: 65535 objects is stored.
  say "[$p] (5b) a value past the document ceiling is refused at the verb tier"
  objs() { awk -v n="$1" 'BEGIN{printf "["; for(i=0;i<n;i++) printf "%s{\"a\":0}", (i?",":""); printf "]"}'; }
  local CEIL=65536 IN="$RUN_DIR/ceiling.in" c out o
  code "[$p] deploy ty/{id}:big with extra fuel" 201 "${AH[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$TBIG" "$B/v1/modules?verb=ty/{id}:big&kind=action&exec=public&lang=text/javascript&fuel=50000000000&$WALL"
  for o in tp/31 tp/32 tp/33 ty/31 ty/32 ty/33 ty/34; do
    code "[$p] alice seeds $o" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"1"}' "$B/v1/$o"
  done
  vref() { local d="$1" url="$2" out; shift 2; out="$(curl -gs -w '\n%{http_code}' "${AH[@]}" -X POST "$@" "$url")"
    case "$out" in *$'\n'422) case "$out" in *invalid-input*) ok "$d";; *) bad "$d — 422 without invalid-input: '${out:0:300}'";; esac;; *) bad "$d — wanted 422, got '${out:0:300}'";; esac; }
  { printf 'setj kbig '; objs $((CEIL+1)); } >"$IN"
  vref "[$p] probe set of a json value with 65537 objects is refused 422 invalid-input" "$B/v1/tp/31:probe" --data-binary @"$IN"
  { printf 'setatj tp/32 kbig '; objs $((CEIL+1)); } >"$IN"
  vref "[$p] probe set-at of a json value with 65537 objects on a foreign object is refused" "$B/v1/tp/31:probe" --data-binary @"$IN"
  case "$p" in */atomic-invocation) ;; *)  # set-at-if is refused 501 under atomic-invocation (ADR-0061)
    { printf 'cas tp/32 kbig '; objs $((CEIL+1)); printf ' -'; } >"$IN"
    vref "[$p] probe set-at-if of a json value with 65537 objects is refused 422 invalid-input" "$B/v1/tp/31:probe" --data-binary @"$IN";;
  esac
  vref "[$p] js obj.set of 65537 objects is refused 422 invalid-input" "$B/v1/ty/31:big" --data '{"k":"kbig","n":65537}'
  vref "[$p] js obj.setAt of 65537 objects on a foreign object is refused" "$B/v1/ty/31:big" --data '{"path":"ty/32","k":"kbig","n":65537}'
  for o in tp/31 tp/32 ty/31 ty/32; do nbody "[$p] nothing named kbig was stored on $o" '"kbig"' "${AH[@]}" "$B/v1/$o"; done
  # Two properties, each under the ceiling and over it together: the second is refused and not stored.
  code "[$p] js obj.set of 40000 objects fits" 200 "${AH[@]}" -X POST --data '{"k":"ta","n":40000}' "$B/v1/ty/33:big"
  c="$(curl -gs -o /dev/null -w '%{http_code}' "${AH[@]}" -X POST --data '{"k":"tb","n":40000}' "$B/v1/ty/33:big")"
  case "$c" in 413|422) ok "[$p] a second 40000 objects on the same object is refused (HTTP $c)";; *) bad "[$p] the second 40000 objects wanted 413 or 422, got $c";; esac
  nbody "[$p] the refused second property was not stored" '"tb"' "${AH[@]}" "$B/v1/ty/33"
  # Controls: the ceiling itself is stored, so the refusals above are the limit and not a verb that cannot build the value.
  { printf 'setj kok '; objs $((CEIL-1)); } >"$IN"
  out="$(curl -gs "${AH[@]}" -X POST --data-binary @"$IN" "$B/v1/tp/33:probe")"
  [ "$out" = ok ] && ok "[$p] control: the probe stores 65535 objects" || bad "[$p] control: the probe wanted ok, got '${out:0:300}'"
  out="$(curl -gs "${AH[@]}" -X POST --data '{"k":"kok","n":65535}' "$B/v1/ty/34:big")"
  [ "$out" = ok ] && ok "[$p] control: js obj.set of 65535 objects is stored" || bad "[$p] control: js wanted ok, got '${out:0:300}'"
}

# ---- (9) set-at-if for a principal who may write a property and may not read it ---------------------
#
# The drop box (`read: [owner]`, `write: [public]`), a declared member whose acl admits a write and no
# read, and a set `final` property: bob's `expected` is never compared, so the right value, a wrong one
# and none are all 412 and the stored value never changes. Each case runs through the Rust probe and
# the JavaScript tier (the Python tier is in py-parity-test.sh). Controls: alice may read, so her
# matching swap lands and a stale one is 412; a runs_as=owner verb bob triggers reads as alice, so its
# swap lands; at a path with no object `expected` none creates it and a second create fails.
# Not run at atomic-invocation: set-at-if is refused there outright (ADR-0061).
nr_matrix() {
  local p="$1" A BT; case "$p" in */atomic-invocation) return;; esac
  A="$(mint alice)"; BT="$(mint bob)"
  local AH=(-H "Authorization: Bearer $A") BH=(-H "Authorization: Bearer $BT") J=(-H 'Content-Type: application/json')
  local DROPP='{"read":["owner"],"write":["public"],"delete":["owner"]}' OPENP='{"read":["public"],"write":["public"],"delete":["owner"]}'
  say "[$p] (9) set-at-if for a writer who may not read"
  # tp/1:probe and ty/1:js come from the typed-values cells; bob runs them as himself.
  code "[$p] vacuity: bob can run the probe" 200 "${BH[@]}" -X POST --data-binary 'gett nope' "$B/v1/tp/1:probe"
  code "[$p] alice creates the drop box nr/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data "{\"k\":\"x\",\"\$policy\":$DROPP}" "$B/v1/nr/1"
  code "[$p] control: bob cannot read nr/1" 404 "${BH[@]}" "$B/v1/nr/1"
  pcas() { local d="$1" w="$2" in="$3"; code "$d" "$w" "${BH[@]}" -X POST --data-binary "$in" "$B/v1/tp/1:probe"; }
  jcas() { local d="$1" w="$2" in="$3"; code "$d" "$w" "${BH[@]}" -X POST --data "$in" "$B/v1/ty/1:js"; }
  pcas "[$p] probe: the stored value as expected is 412" 412 'cas nr/1 k "bob" t:x'
  pcas "[$p] probe: a wrong value is 412" 412 'cas nr/1 k "bob" t:zzz'
  pcas "[$p] probe: none is 412" 412 'cas nr/1 k "bob" -'
  jcas "[$p] js: the stored value as expected is 412" 412 '{"op":"cas","path":"nr/1","k":"k","v":"bob","exp":"x"}'
  jcas "[$p] js: a wrong value is 412" 412 '{"op":"cas","path":"nr/1","k":"k","v":"bob","exp":"zzz"}'
  jcas "[$p] js: none is 412" 412 '{"op":"cas","path":"nr/1","k":"k","v":"bob"}'
  body "[$p] the stored value never changed" '"k":"x"' "${AH[@]}" "$B/v1/nr/1"
  # Controls on their own object, so a host that wrongly lets bob's `none` overwrite nr/1 cannot break them.
  code "[$p] alice creates the readable-by-owner object nr/2" 201 "${AH[@]}" -X PUT "${J[@]}" --data "{\"k\":\"x\",\"\$policy\":$DROPP}" "$B/v1/nr/2"
  code "[$p] control: alice's stale expected is 412" 412 "${AH[@]}" -X POST --data-binary 'cas nr/2 k "alice" t:zzz' "$B/v1/tp/1:probe"
  code "[$p] control: alice's matching swap lands" 200 "${AH[@]}" -X POST --data-binary 'cas nr/2 k "alice" t:x' "$B/v1/tp/1:probe"
  body "[$p] control: and it was stored" '"k":"alice"' "${AH[@]}" "$B/v1/nr/2"

  # A set final property: 412, not property-final.
  deploy "$A" "nrf:decl" action 'function invoke(i){ return "d"; }' '[{"name":"f","final":true,"acl":{"read":["public"],"write":["public"]}}]'
  code "[$p] alice creates the final drop box nrf" 201 "${AH[@]}" -X PUT "${J[@]}" --data "{\"f\":\"x\",\"\$policy\":$DROPP}" "$B/v1/nrf"
  jcas "[$p] js: set final property, the stored value is 412" 412 '{"op":"cas","path":"nrf","k":"f","v":"bob","exp":"x"}'
  jcas "[$p] js: set final property, none is 412" 412 '{"op":"cas","path":"nrf","k":"f","v":"bob"}'
  body "[$p] the final value never changed" '"f":"x"' "${AH[@]}" "$B/v1/nrf"
  body "[$p] control: alice, who may read, is told property-final" 'property-final' "${AH[@]}" -X POST --data '{"op":"cas","path":"nrf","k":"f","v":"alice","exp":"x"}' "$B/v1/ty/1:js"

  # A declared member whose acl admits a write and no read, on an object bob may read.
  deploy "$A" "nrm:decl" action 'function invoke(i){ return "d"; }' '[{"name":"m","acl":{"read":["owner"],"write":["public"]}}]'
  code "[$p] alice creates nrm (readable, writable by all)" 201 "${AH[@]}" -X PUT "${J[@]}" --data "{\"m\":\"x\",\"open\":\"o\",\"\$policy\":$OPENP}" "$B/v1/nrm"
  code "[$p] control: bob reads the object" 200 "${BH[@]}" "$B/v1/nrm"
  nbody "[$p] control: but not the member" '"m"' "${BH[@]}" "$B/v1/nrm"
  pcas "[$p] probe: member, the stored value is 412" 412 'cas nrm m "bob" t:x'
  pcas "[$p] probe: member, a wrong value is 412" 412 'cas nrm m "bob" t:zzz'
  pcas "[$p] probe: member, none is 412" 412 'cas nrm m "bob" -'
  jcas "[$p] js: member, the stored value is 412" 412 '{"op":"cas","path":"nrm","k":"m","v":"bob","exp":"x"}'
  jcas "[$p] js: member, none is 412" 412 '{"op":"cas","path":"nrm","k":"m","v":"bob"}'
  body "[$p] the member never changed" '"m":"x"' "${AH[@]}" "$B/v1/nrm"
  pcas "[$p] control: a member bob may read swaps on a match" 200 'cas nrm open "bob" t:o'
  pcas "[$p] control: and is 412 on a mismatch" 412 'cas nrm open "bob2" t:o'

  # runs_as=owner: the verb reads as alice, so the compare is made and a match swaps.
  code "[$p] alice creates the drop box nr/3" 201 "${AH[@]}" -X PUT "${J[@]}" --data "{\"k\":\"x\",\"\$policy\":$DROPP}" "$B/v1/nr/3"
  deploy "$A" "nrr:go" action 'function invoke(i){ obj.setAtIf("nr/3","k","viaowner","x"); return "ok"; }' '[{"name":"nrrnote"}]' '&runs_as=owner'
  body "[$p] control: bob's runs_as=owner verb compares as alice and swaps" 'ok' "${BH[@]}" -X POST "$B/v1/nrr:go"
  body "[$p] control: and it landed" '"k":"viaowner"' "${AH[@]}" "$B/v1/nr/3"

  # No object at the path: expected is evaluated as for any caller.
  pcas "[$p] probe: none creates the object at a free path" 200 'cas nrfree k "first" -'
  pcas "[$p] probe: a second create-if-absent is 412" 412 'cas nrfree k "second" -'
  body "[$p] the first value stands" '"k":"first"' "${BH[@]}" "$B/v1/nrfree"
}

# ---- (6) an unresolvable governing policy fails closed on every write path ------------------------
#
# The stored record is rewritten with the host stopped: the data plane validates `$policy` and a verb cannot
# write `$owner`, so the bad shapes only arise from a store edit or a restored snapshot.
BADOP='function invoke(i){ try { if (String(i)==="rem") { obj.remove("x"); } else { obj.set("x","1"); } return "ok"; } catch(e){ return "err:" + (e.code || e.message); } }'

# corrupt_store <owner7-path> <badpolicy-path> <ownerless-path>: set $owner to the number 7 on the first, an
# unparseable $policy string on the second, and drop $owner and set an unparseable $policy on the third. A failed edit fails the suite loudly. FsStore keeps one file per object,
# named by the sha256 of its path.
corrupt_store() {
  python3 -I - "$DATA/store/state" "$1" "$2" "$3" <<'PY' || { bad "could not rewrite the stored records"; return 1; }
import hashlib, json, sys
state, o7, bp, ol = sys.argv[1:5]
def edit(path, key, val):
    f = "%s/%s.json" % (state, hashlib.sha256(path.encode()).hexdigest())
    d = json.load(open(f))
    assert "x" in d, f
    d[key] = val
    json.dump(d, open(f, "w"))
edit(o7, "$owner", 7)
edit(bp, "$policy", '{"read":["public"],"deny":[]}')
edit(ol, "$policy", '{"read":["public"],"deny":[]}')
f = "%s/%s.json" % (state, hashlib.sha256(ol.encode()).hexdigest())
d = json.load(open(f))
assert "$owner" in d, f
del d["$owner"]
json.dump(d, open(f, "w"))
PY
}

corrupt_matrix() {
  local p="$1" A B_ AH BH
  A="$(mint alice)"; B_="$(mint bob)"
  AH=(-H "Authorization: Bearer $A"); BH=(-H "Authorization: Bearer $B_")
  local J=(-H 'Content-Type: application/json')
  say "[$p] (6) an unresolvable own policy fails closed on the blob PUT and the bound set / remove"
  deploy "$A" 'cr/{id}:op' action "$BADOP" '[{"name":"unrelated"}]'
  deploy "$A" 'cp/{id}:op' action "$BADOP" '[{"name":"unrelated"}]'
  deploy "$A" 'co/{id}:op' action "$BADOP" '[{"name":"unrelated"}]'
  # cr/1: a non-string $owner. cp/1: an unparseable own $policy. Both are public-write at birth.
  code "[$p] alice seeds cr/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"0","$policy":{"read":["public"],"write":["public"]}}' "$B/v1/cr/1"
  code "[$p] alice seeds cp/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"0","$policy":{"read":["public"],"write":["public"]}}' "$B/v1/cp/1"
  # co/1 loses its $owner in the edit below: an existing ownerless object with an unparseable own $policy.
  code "[$p] alice seeds co/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"0","$policy":{"read":["public"],"write":["public"]}}' "$B/v1/co/1"
  body  "[$p] vacuity: before the edit bob's bound set lands on cr/1" 'ok' "${BH[@]}" -X POST --data set "$B/v1/cr/1:op"
  [ -n "$BLOB" ] || { BLOB="$(mktemp "${TMPDIR:-/tmp}/restact-object-parity-blob.XXXXXX")"; printf 'PNG' >"$BLOB"; }

  # Keep the same data directory across the restart.
  local flags=(); case "$p" in isolation/*) flags+=(RESTACT_ISOLATION=process);; esac
  case "$p" in */atomic-invocation) flags+=(RESTACT_CONSISTENCY=atomic-invocation);; *) flags+=(RESTACT_CONSISTENCY=conditional);; esac
  stop_host
  corrupt_store cr/1 cp/1 co/1 || return
  restart_host "${flags[@]}" || return

  for o in cr/1 cp/1 co/1; do
    code "[$p] control: the GET on $o is 503" 503 "${BH[@]}" "$B/v1/$o"
    code "[$p] control: the JSON PUT on $o is 503" 503 "${BH[@]}" -X PUT "${J[@]}" --data '{"x":"9"}' "$B/v1/$o"
    code "[$p] the blob PUT on $o is 503" 503 "${BH[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$BLOB" "$B/v1/$o"
    code "[$p] the guest sees the refusal at the call, not a failed commit ($o)" 200 "${BH[@]}" -X POST --data set "$B/v1/$o:op"
    body "[$p] a bound set on $o answers unavailable (stranger)" 'unavailable' "${BH[@]}" -X POST --data set "$B/v1/$o:op"
    body "[$p] a bound set on $o answers unavailable (owner)" 'unavailable' "${AH[@]}" -X POST --data set "$B/v1/$o:op"
    body "[$p] a bound remove on $o answers unavailable (stranger)" 'unavailable' "${BH[@]}" -X POST --data rem "$B/v1/$o:op"
    body "[$p] a bound remove on $o answers unavailable (owner)" 'unavailable' "${AH[@]}" -X POST --data rem "$B/v1/$o:op"
  done
}

# ---- (7) a declared default applies only to an `inherit` instance member --------------------------

P1106='[{"name":"color","default":"red"},{"name":"tint","default":"blue","inherit":true},{"name":"tally","scope":"shared","default":0}]'
D1106='function invoke(i){ function f(v){ return (v===null||v===undefined)?"none":JSON.stringify(v); }
  var o=[]; ["color","tint","tally"].forEach(function(k){ o.push(k+"="+f(obj.get(k))+"/"+f(obj.getAt("w/1",k))); });
  return o.join(","); }'

default_matrix() {
  local p="$1" A; A="$(mint alice)"
  local AH=(-H "Authorization: Bearer $A") J=(-H 'Content-Type: application/json')
  say "[$p] (7) a declared default is read only for an inherit instance member"
  deploy "$A" 'w/{id}:dflt' action "$D1106" "$P1106"
  code "[$p] alice seeds w/1 with no members" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{}' "$B/v1/w/1"
  local R; R="$(curl -gs "${AH[@]}" -X POST "$B/v1/w/1:dflt")"
  case "$R" in *tint=*) ok "[$p] vacuity: the verb ran and answered ($R)";; *) bad "[$p] the verb did not answer as expected: '$R'";; esac
  case "$R" in *'tint="blue"/"blue"'*) ok "[$p] control: an inherit member reads its default (bound get and get-at)";; *) bad "[$p] inherit member default missing from '$R'";; esac
  case "$R" in *'color=none/none'*) ok "[$p] a non-inherit member reads absent (bound get and get-at)";; *) bad "[$p] non-inherit member read a default: '$R'";; esac
  case "$R" in *'tally=none/none'*) ok "[$p] a shared member reads absent (bound get and get-at)";; *) bad "[$p] shared member read a default: '$R'";; esac
  local G; G="$(curl -gs "${AH[@]}" "$B/v1/w/1")"
  case "$G" in *'"tint":"blue"'*) ok "[$p] control: the data plane shows the inherit default";; *) bad "[$p] data plane lacks the inherit default: '$G'";; esac
  case "$G" in *'"color"'*) bad "[$p] the data plane shows a non-inherit default: '$G'";; *) ok "[$p] the data plane shows no non-inherit default";; esac

  # An absent object reads no default either (restact#539); its own write makes it exist.
  local R2; R2="$(curl -gs "${AH[@]}" -X POST "$B/v1/w/2:dflt")"
  case "$R2" in *tint=*) ok "[$p] vacuity: the verb ran on absent w/2 ($R2)";; *) bad "[$p] the verb did not answer on absent w/2: '$R2'";; esac
  case "$R2" in *'tint=none/'*) ok "[$p] an absent object's inherit default reads absent on the bound get";; *) bad "[$p] absent w/2 bound get read a default: '$R2'";; esac
  deploy "$A" 'w/{id}:gat' action 'function invoke(i){ var v=obj.getAt("w/3","tint"); return (v===null||v===undefined)?"none":JSON.stringify(v); }' '[{"name":"gatnote"}]'
  exact_body "[$p] get-at of an absent path's inherit default reads absent" 'none' "${AH[@]}" -X POST "$B/v1/w/1:gat"
  code "[$p] the data plane reads absent w/2 as 404" 404 "${AH[@]}" "$B/v1/w/2"
  deploy "$A" 'w/{id}:rwd' action 'function invoke(i){ obj.set("rwnote","1"); return JSON.stringify(obj.get("tint")); }' '[{"name":"rwnote"}]'
  exact_body "[$p] after its own set the bound get reads the inherit default" '"blue"' "${AH[@]}" -X POST "$B/v1/w/4:rwd"
}

# restart_host <env...>: start a host on the existing data directory (start_host would wipe it).
restart_host() {
  stop_host
  env RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" \
      RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to restart (see $LOG)"; return 1; }
}

for CONS in conditional atomic-invocation; do
  say "In-process backend, consistency=$CONS"
  start_host RESTACT_CONSISTENCY=$CONS || exit 1
  matrix "inproc/$CONS"
  typed_matrix "inproc/$CONS"
  nr_matrix "inproc/$CONS"
  corrupt_matrix "inproc/$CONS"
  default_matrix "inproc/$CONS"
  say "Process isolation, consistency=$CONS"
  start_host RESTACT_ISOLATION=process RESTACT_CONSISTENCY=$CONS || exit 1
  matrix "isolation/$CONS"
  typed_matrix "isolation/$CONS"
  nr_matrix "isolation/$CONS"
  corrupt_matrix "isolation/$CONS"
  default_matrix "isolation/$CONS"
done

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
