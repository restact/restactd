#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Consolidated object-plane, CAS, self-path, property-removal, object-parity, atomic-invocation,
# policy-inheritance, governed-creation and refusal-scrub black-box suite.
#
# Groups are independent: each boots its own hosts and tokens, and a group whose host will not boot fails alone.
# Shares open and HS256 hosts across compatible feature groups while preserving every assertion
# across both executor backends (in-process and RESTACT_ISOLATION=process) and consistency levels:
#   Group 1 (open, conditional):        ADR-0061 CAS + If-Match/If-None-Match + concurrent obj.setAtIf +
#                                       ADR-0080 obj.path() self-path matrix;
#   Group 2 (open, atomic-invocation):  ADR-0046 discard-on-trap, read-your-writes, set-at-if refused, @x refused,
#                                       per-verb commit in a call tree;
#   Group 3 (HS256, conditional):       policy-inheritance flag-off, self-path runs_as=owner,
#                                       runs_as + invoker kept over a code write and a rollback,
#                                       ADR-0127 put-null-removes + object-remove (Wasm/JS/Py) + restart persistence,
#                                       object-parity (prop: check, inherited bound get, read-set holder,
#                                       ADR-0136 typed values, U+0000 refusal, 65536 doc ceiling,
#                                       non-reader set-at-if, declared defaults, corrupt-store fail-closed);
#   Group 4 (HS256, atomic-invocation): ADR-0112 inherited values gated at holder + object-parity at atomic-invocation;
#   Group 5 (HS256, policy-inheritance): ADR-0062 prefix-inherited policy + governed-creation gate-off +
#                                       restactd#1495 refusal-detail identity scrub (JS/Py/delegated/HTTP/legacy) +
#                                       restactd#2183 caller access facet (?meta=access) +
#                                       restactd#2329 parent/child creation race, both backends;
#   Group 6 (HS256, governed-creation): ADR-0085 governed creation + verb write on unreadable object (both
#                                       consistency levels & backends);
#   Group 7 (no auth):                  the D2 boot interlock (governed creation without inheritance refuses to boot);
#   Group 8 (HS256, strict binding):    strict-binding identity-scrub check;
#   Group 9 (boot + HS256):             RESTACT_CREATION_ALLOW / RESTACT_REGISTRATION_ALLOW boot refusals and boot
#                                       line, and the creation list over HTTP on both backends.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
JA='Content-Type: application/json'
UIJSON=application/vnd.restact.ui%2Bjson
PASS=0; FAIL=0; HOST=; DATA=; BLOB=; run_dir_init cas; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER="${RESTACT_PY_RUNNER_WASM:-examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"
OBJ_PROBE=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm
RM_PROBE=examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm
SECRET="cas-consolidated-secret-$$-padding-to-32-bytes"
MARK=zzmark1495
OWN=zzowner1495
OTH=zzother1495
ACT=zzactor1495

SKIPPED=0
skip() { SKIPPED=$((SKIPPED+1)); printf '  \033[33mSKIP\033[0m %s\n' "$*"; }
# need_js WHAT: true when the JS runner is built; else a loud SKIP (RESTACT_REQUIRE_JS=1 refuses to start without it).
need_js() { [ "$HAVE_JS" = 1 ] && return 0; skip "$1: JS runner not built (scripts/build-js-runner.sh)"; return 1; }
# need_probe WHAT: true when the obj-probe guest exists; else a counted SKIP (probe_build already failed the run then).
need_probe() { [ -f "$OBJ_PROBE" ] && return 0; skip "$1: obj-probe is not built"; return 1; }
say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }
exact() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; [ "$g" = "$w" ] && ok "$d" || bad "$d — wanted '$w', got '$g'"; }
jf() { python3 -c 'import sys,json; print(json.load(sys.stdin).get(sys.argv[1], ""))' "$1"; }
is_pw() { [[ "$2" =~ ^[A-Za-z0-9_-]{43}$ ]] && ok "$1" || bad "$1 — '$2' is not a pairwise identifier"; }
same_val() { [ "$2" = "$3" ] && ok "$1" || bad "$1 — '$2' vs '$3'"; }
differ_val() { [ "$2" != "$3" ] && ok "$1" || bad "$1 — both are '$2'"; }
want_sub() { case "$3" in *"$2"*) ok "$1";; *) bad "$1 - wanted *$2*, got '$3'";; esac; }
etag_of() { curl -gs -o /dev/null -D - "$@" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}'; }
# refused <desc> <name> curl-args: 400 invalid-input whose detail and errors[0] name the query parameter.
refused() {
  local d="$1" w="$2"; shift 2; local g c; g="$(curl -gs -w '\n%{http_code}' "$@")"; c="${g##*$'\n'}"; g="${g%$'\n'*}"
  if [ "$c" = 400 ] && printf '%s' "$g" | jq -e --arg n "$w" --arg q "'" '.restact_code == "invalid-input" and .errors[0].source.parameter == $n and (.detail | contains($q + $n + $q))' >/dev/null 2>&1
  then ok "$d (400 names $w)"; else bad "$d — wanted 400 naming '$w', got $c $g"; fi
}

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; test_host_kill_port; [ -n "$DATA" ] && rm -rf "$DATA"; [ -n "$BLOB" ] && rm -f "$BLOB"; run_dir_finish "$rc"; }
trap cleanup EXIT

# launch_host [KEY=VAL...]: start host on current $DATA.
launch_host() {
  stop_host
  env RESTACT_DATA_DIR="$DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_PY_RUNNER_WASM="$PY_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do
    curl -sf "$B/healthz" >/dev/null 2>&1 && return 0
    kill -0 "$HOST" 2>/dev/null || break   # a refused boot fails now, not after the full window
    sleep 0.1
  done
  bad "host failed to start (see $LOG)"; stop_host; return 1
}
# start_host [KEY=VAL...]: fresh data dir + launch.
start_host() {
  HOST_ENV=("$@")
  stop_host
  curl -sf "$B/healthz" >/dev/null 2>&1 && { bad "something already answers on $B; refusing to reuse it"; return 1; }
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-cas.XXXXXX")"
  launch_host "$@"
}

# restart_host: the same host configuration over the same data directory, so a restart cell owns its restart.
restart_host() { launch_host "${HOST_ENV[@]}"; }

mint() { RESTACT_JWT_SECRET="$SECRET" ./target/debug/restactd token mint --sub "$1"; }

# ---- Prerequisites ------------------------------------------------------------------------------
say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
HAVE_JS=0; [ -f "$JS_RUNNER" ] && HAVE_JS=1
HAVE_PY=0; [ -f "$PY_RUNNER" ] && HAVE_PY=1
if [ "$HAVE_JS" = 0 ] && [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then echo "FAIL: JS runner missing ($JS_RUNNER) and RESTACT_REQUIRE_JS=1" >&2; exit 2; fi
if [ "$HAVE_PY" = 0 ] && [ "${RESTACT_REQUIRE_PY:-0}" = 1 ]; then echo "FAIL: Python runner missing ($PY_RUNNER) and RESTACT_REQUIRE_PY=1" >&2; exit 2; fi

# ---- Group 1: CAS (ADR-0061) + Self-path (ADR-0080) on open conditional host --------------------
CAS_SWAP='function invoke(i){ var p=JSON.parse(i); obj.setAtIf("cas/slot","v",String(p.val), p.exp===null?undefined:String(p.exp)); return "ok"; }'
CAS_APPEND='function invoke(i){ for(var k=0;k<50;k++){ var prev=obj.getAt("cas/list","items"); var list=JSON.parse(prev||"[]"); list.push(String(i)); try{ obj.setAtIf("cas/list","items",JSON.stringify(list),prev); return "len:"+list.length; }catch(e){ if(String(e&&e.message).indexOf("\u0001precondition-failed\u0001")<0) throw e; } } throw new Error("retry exhausted"); }'
CAS_CONC='function invoke(i){ for(var k=0;k<50;k++){ var prev=obj.getAt("cas/conc","items"); var list=JSON.parse(prev||"[]"); list.push(String(i)); try{ obj.setAtIf("cas/conc","items",JSON.stringify(list),prev); return "len:"+list.length; }catch(e){ if(String(e&&e.message).indexOf("\u0001precondition-failed\u0001")<0) throw e; } } throw new Error("retry exhausted"); }'
POL_CONC='function invoke(i){ for(var k=0;k<50;k++){ var prev=obj.getAt("pol/conc","items"); var list=JSON.parse(prev||"[]"); list.push(String(i)); try{ obj.setAtIf("pol/conc","items",JSON.stringify(list),prev); return "len:"+list.length; }catch(e){ if(String(e&&e.message).indexOf("\u0001precondition-failed\u0001")<0) throw e; } } throw new Error("retry exhausted"); }'

WHERE='function invoke(i){ return JSON.stringify({p: obj.path()}); }'
ADDR='function invoke(i){ var me=obj.path();
  var kids=obj.query({prefix: me + "/", limit: 50}).objects.map(function(o){return o.path;});
  return JSON.stringify({me: me, title: obj.getAt(me,"title"), kids: kids}); }'
STAMP='function invoke(i){ obj.setAt("witness/"+i, "saw", obj.path()); return "ok"; }'
INNER='function invoke(i){ return JSON.stringify({p: obj.path()}); }'
OUTER='function invoke(i){ return JSON.stringify({outer: obj.path(), inner: JSON.parse(compose("inner/i9:report","")).p}); }'
HOOK='function invoke(i){ obj.setAt("hookwitness", "saw", obj.path()); return "ok"; }'

concurrent_posts() {
  local route="$1" n="$2" tag="$3" i pids="" pid out
  out="$RUN_DIR/cas-conc.$$"
  rm -f "$out".*
  for i in $(seq 1 "$n"); do
    curl -gs -o /dev/null -w '%{http_code}' -X POST --data "$tag$i" "$B/act/$route" >"$out.$i" &
    pids="$pids $!"
  done
  for pid in $pids; do wait "$pid"; done
  for i in $(seq 1 "$n"); do printf '%s ' "$(cat "$out.$i")"; done
  rm -f "$out".*
}

# get and get-at answer from the object as the call's own earlier writes leave it.
RYW_HOLDER='function invoke(i){ var a=obj.get("p"); obj.setAt("ryw/h","p","v2"); return a+"|"+obj.get("p")+"|"+obj.getAt(obj.path(),"p"); }'
RYW_SWAP='function invoke(i){ var me=obj.path(); obj.setAtIf(me,"p","v2","v1"); var g=obj.get("p"), at=obj.getAt(me,"p"); obj.set("p",g+"x"); return g+"|"+at; }'

# ryw_holder P: the bound child inherits p, and the call writes it on the holder.
ryw_holder() {
  local p="$1"
  code "[$p] seed ryw/h" 201 -X PUT -H "$JA" --data '{"p":"v1"}' "$B/act/ryw/h"
  code "[$p] seed ryw/h/c" 201 -X PUT -H "$JA" --data '{"own":"c"}' "$B/act/ryw/h/c"
  code "[$p] deploy ryw/h/c:run" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$RYW_HOLDER" "$B/act/modules?verb=ryw/h/c:run&kind=action&lang=text/javascript&$WALL"
  code "[$p] declare ryw/h/c:run props" 204 -X PUT -H "$JA" --data '{"dataProperties":[{"name":"p","inherit":true}]}' "$B/act/ryw/h/c:run/props"
  exact "[$p] get and get-at see the call's set-at of the holder" 'v1|v2|v2' -X POST --data go "$B/act/ryw/h/c:run"
  body "[$p] the holder write is stored" '"p":"v2"' "$B/act/ryw/h"
}

# parsed_body FILE NAME COUNT: a JSON object whose member NAME is COUNT small records.
parsed_body() { python3 -c 'import json,sys; json.dump({sys.argv[2]: [{"x":1,"y":2}] * int(sys.argv[3])}, open(sys.argv[1], "w"), separators=(",", ":"))' "$1" "$2" "$3"; }
# restactd#2360: an object's parsed size is capped at write, on the data plane and from a verb.
parsed_cap_matrix() {
  local p="$1" d="$RUN_DIR/pc.$$" op
  local PCJ='function invoke(i){ var v=Array.from({length:Number(i.split(" ")[1])},function(){return {x:1,y:2};}), op=i.split(" ")[0], me=obj.path();
    if(op==="set") obj.set("k",v); else if(op==="setat") obj.setAt("pc/other","k",v); else obj.setAtIf("pc/cas"+v.length,"k",v,null); return "ok"; }'
  say "[$p] parsed-size cap"
  parsed_body "$d.under" k 18000; parsed_body "$d.over" k 50000; parsed_body "$d.a" a 22000; parsed_body "$d.b" b 22000
  code "[$p] a PUT under the parsed-size cap is stored" 201 -X PUT -H "$JA" --data-binary "@$d.under" "$B/act/pcd/under"
  body "[$p] a PUT over it is object-too-large" '"restact_code":"object-too-large"' -X PUT -H "$JA" --data-binary "@$d.over" "$B/act/pcd/over"
  code "[$p] a PUT over it is 413" 413 -X PUT -H "$JA" --data-binary "@$d.over" "$B/act/pcd/over"
  code "[$p] and stores nothing" 404 "$B/act/pcd/over"
  code "[$p] the first half is stored" 201 -X PUT -H "$JA" --data-binary "@$d.a" "$B/act/pcd/merge"
  code "[$p] a second PUT that would pass the cap is 413" 413 -X PUT -H "$JA" --data-binary "@$d.b" "$B/act/pcd/merge"
  nbody "[$p] and writes nothing" '"b":' "$B/act/pcd/merge"
  need_js "[$p] parsed-size cap from a verb" || return 0
  code "[$p] deploy pc/{id}:wr" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$PCJ" "$B/act/modules?verb=pc/%7Bid%7D:wr&kind=action&lang=text/javascript&fuel=50000000000&$WALL"
  # PATCH reaches an object through its accessor verb, so it is held to the cap there.
  code "[$p] deploy pcd/{id}:set" 201 -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ obj.set("b",JSON.parse(i).b); return "ok"; }' "$B/act/modules?verb=pcd/%7Bid%7D:set&kind=action&lang=text/javascript&fuel=50000000000&$WALL"
  code "[$p] a PATCH that would pass the cap is 413" 413 -X PATCH -H "$JA" --data-binary "@$d.b" "$B/act/pcd/merge"
  nbody "[$p] and the PATCH wrote nothing" '"b":' "$B/act/pcd/merge"
  for op in set setat cas; do
    code "[$p] verb $op under the cap" 200 -X POST --data "$op 18000" "$B/act/pc/$op:wr"
    code "[$p] verb $op over the cap is 413" 413 -X POST --data "$op 50000" "$B/act/pc/$op-over:wr"
  done
  code "[$p] a refused bound set stored nothing" 404 "$B/act/pc/set-over"
  rm -f "$d".*
}

# cap_answer BASE PATH-SUFFIX CURL-ARGS...: status, headers but Date, and body, the object path written {p}.
cap_answer() {
  local path="$1"; shift
  curl -gs -D - -H 'Expect:' "$@" "$B/$path" | tr -d '\r' | grep -iv '^date:' | sed "s|${path#act/}|{p}|g"
}
# restactd#2414: a write over an object cap answers a caller who may not read the object as at an absent path.
hidden_cap_matrix() {
  local p="hc-$1" d="$RUN_DIR/hc.$$" AH BH cap free got
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  say "[$p] a write over a cap at a hidden object"
  parsed_body "$d.parsed" k 50000
  python3 -c 'import json,sys; json.dump({"k": "x" * (1<<20)}, open(sys.argv[1], "w"))' "$d.bytes"
  python3 -c 'import json,sys; json.dump({"p%d" % i: 1 for i in range(1024)}, open(sys.argv[1], "w"))' "$d.props"
  for cap in parsed bytes props; do
    code "[$p] seed a hidden object ($cap)" 201 -X PUT -H "$AH" -H "$JA" -d '{"a":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/$p/h-$cap"
    code "[$p] control: bob cannot read it ($cap)" 404 -H "$BH" "$B/act/$p/h-$cap"
    free="$(cap_answer "act/$p/a-$cap" -X PUT -H "$BH" -H "$JA" --data-binary "@$d.$cap")"
    want_sub "[$p] the absent path is object-too-large ($cap)" '"restact_code":"object-too-large"' "$free"
    got="$(cap_answer "act/$p/h-$cap" -X PUT -H "$BH" -H "$JA" --data-binary "@$d.$cap")"
    same_val "[$p] the hidden object answers as the absent path ($cap)" "$free" "$got"
    body "[$p] the hidden object is unchanged ($cap)" '{"a":"1"' -H "$AH" "$B/act/$p/h-$cap"
  done
  rm -f "$d".*
  need_js "[$p] a verb's write over a cap at a hidden object" || return 0
  code "[$p] deploy the writer" 201 -X POST -H "$AH" -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ obj.setAt(i,"k",Array.from({length:50000},function(){return {x:1,y:2};})); return "ok"; }' "$B/act/modules?verb=$p-w/%7Bid%7D:wr&kind=action&exec=public&lang=text/javascript&fuel=50000000000&$WALL"
  free="$(cap_answer "act/$p-w/1:wr" -X POST -H "$BH" -H 'Content-Type: text/plain' --data-binary "$p/a-verb")"
  want_sub "[$p] set-at at an absent path is object-too-large" '"restact_code":"object-too-large"' "$free"
  code "[$p] seed a hidden object (verb)" 201 -X PUT -H "$AH" -H "$JA" -d '{"a":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/$p/h-verb"
  got="$(cap_answer "act/$p-w/1:wr" -X POST -H "$BH" -H 'Content-Type: text/plain' --data-binary "$p/h-verb")"
  same_val "[$p] set-at at a hidden object answers as at an absent path" "$free" "$got"
  nbody "[$p] set-at wrote nothing" '"k":' -H "$AH" "$B/act/$p/h-verb"
  code "[$p] deploy the bound writer" 201 -X POST -H "$AH" -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ obj.set("k",Array.from({length:50000},function(){return {x:1,y:2};})); return "ok"; }' "$B/act/modules?verb=$p-b/%7Bid%7D:set&kind=action&exec=public&lang=text/javascript&fuel=50000000000&$WALL"
  local how method type suffix
  for how in set PATCH; do
    if [ "$how" = set ]; then method=POST; type='Content-Type: text/plain'; suffix=':set'
    else method=PATCH; type='Content-Type: application/merge-patch+json'; suffix=''; fi
    free="$(cap_answer "act/$p-b/a-$how$suffix" -X "$method" -H "$BH" -H "$type" --data-binary '{}' | sed "s|$p-b/a-$how|{p}|g")"
    want_sub "[$p] bound $how at an absent path is object-too-large" '"restact_code":"object-too-large"' "$free"
    code "[$p] seed a hidden object (bound $how)" 201 -X PUT -H "$AH" -H "$JA" -d '{"a":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/$p-b/h-$how"
    got="$(cap_answer "act/$p-b/h-$how$suffix" -X "$method" -H "$BH" -H "$type" --data-binary '{}' | sed "s|$p-b/h-$how|{p}|g")"
    same_val "[$p] bound $how at a hidden object answers as at an absent path" "$free" "$got"
    nbody "[$p] bound $how wrote nothing" '"k":' -H "$AH" "$B/act/$p-b/h-$how"
  done
}

# A failed swap answers alike at an absent and a hidden object, whatever the size of the new value (ADR-0238).
hidden_swap_matrix() {
  local p="hs-$1" AH BH size free got
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  need_js "[$p] a swap at a hidden object" || return 0
  say "[$p] a swap at a hidden object"
  code "[$p] deploy the swapper" 201 -X POST -H "$AH" -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ var a=i.split(" "); obj.setAtIf(a[1],"title",a[0],"old"); return "ok"; }' "$B/act/modules?verb=$p-w/%7Bid%7D:swap&kind=action&exec=public&lang=text/javascript&$WALL"
  deploy_props "$(mint alice)" "$p/%7Bid%7D:keep" action 'function invoke(i){ return "ok"; }' '[{"name":"title","maxBytes":4,"acl":{"read":["public"],"write":["public"]}}]'
  code "[$p] seed a hidden object" 201 -X PUT -H "$AH" -H "$JA" -d '{"title":"old","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/$p/hidden"
  for size in abc abcde; do
    free="$(cap_answer "act/$p-w/1:swap" -X POST -H "$BH" -H 'Content-Type: text/plain' --data-binary "$size $p/absent" | sed "s|$p/absent|{p}|g")"
    want_sub "[$p] a failed swap at the absent path is precondition-failed ($size)" '"restact_code":"precondition-failed"' "$free"
    got="$(cap_answer "act/$p-w/1:swap" -X POST -H "$BH" -H 'Content-Type: text/plain' --data-binary "$size $p/hidden" | sed "s|$p/hidden|{p}|g")"
    same_val "[$p] a hidden object answers as the absent path ($size)" "$free" "$got"
  done
  body "[$p] the hidden object is unchanged" '"title":"old"' -H "$AH" "$B/act/$p/hidden"
}

# A verb's refused creation answers alike at an absent and a hidden object, wherever the verb runs.
# The ancestor guard is on under authentication.
hidden_refusal_matrix() {
  local p="hr-$1" AH BH why want free got
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  need_js "[$p] a verb's refused creation at a hidden object" || return 0
  code "[$p] deploy the writer" 201 -X POST -H "$AH" -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ var a=i.split(" "); obj.setAt(a[1],"k",a[0]==="size"?Array.from({length:50000},function(){return {x:1,y:2};}):"v"); return "ok"; }' "$B/act/modules?verb=$p-w/%7Bid%7D:wr&kind=action&exec=public&lang=text/javascript&fuel=50000000000&$WALL"
  for why in size claim; do
    case "$why" in size) want=object-too-large ;; claim) want=ancestor-claim ;; esac
    code "[$p] seed a hidden object ($why)" 201 -X PUT -H "$AH" -H "$JA" -d '{"a":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/$p/h-$why"
    if [ "$why" = claim ]; then
      code "[$p] seed an object below the absent path" 201 -X PUT -H "$AH" -H "$JA" -d '{"a":"1"}' "$B/act/$p/a-$why/c"
      code "[$p] seed an object below the hidden one" 201 -X PUT -H "$AH" -H "$JA" -d '{"a":"1"}' "$B/act/$p/h-$why/c"
    fi
    free="$(cap_answer "act/$p-w/1:wr" -X POST -H "$BH" -H 'Content-Type: text/plain' --data-binary "$why $p/a-$why" | sed "s|$p/a-$why|{p}|g")"
    want_sub "[$p] the absent path is $want" "\"restact_code\":\"$want\"" "$free"
    got="$(cap_answer "act/$p-w/1:wr" -X POST -H "$BH" -H 'Content-Type: text/plain' --data-binary "$why $p/h-$why" | sed "s|$p/h-$why|{p}|g")"
    same_val "[$p] a hidden object answers as an absent path ($why)" "$free" "$got"
    nbody "[$p] the refused write stored nothing ($why)" '"k":' -H "$AH" "$B/act/$p/h-$why"
  done
}

# At the object limit a bound write answers a caller who may not read the object as at an absent path, and
# a write over a size cap is that refusal first. A seeder holds one object, the limit being per owner.
count_cap_matrix() {
  local p="cc-$1" d="$RUN_DIR/cc.$$" how n=0 long sub BH CH SH free got seed base
  shift
  start_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_QUOTA_OBJECTS=3 "$@" || return 1
  say "[$p] bound writes at the object limit"
  need_probe "[$p]" || return 0
  long="$(printf 'x%.0s' $(seq 1 200))"; sub="bob-$long"
  BH="Authorization: Bearer $(RESTACT_JWT_SECRET="$SECRET" ./target/debug/restactd token mint --sub "$sub" --scope identity:disclose)"
  code "[$p] deploy the probe" 201 -X POST -H "Authorization: Bearer $(mint alice)" -H 'Content-Type: application/wasm' --data-binary @"$OBJ_PROBE" "$B/act/modules?verb=$p/%7Bid%7D:run&kind=action&exec=public&object=allow&$WALL"
  code "[$p] declare sec, written by the owner" 204 -X PUT -H "Authorization: Bearer $(mint alice)" -H "$JA" -d '{"dataProperties":[{"name":"sec","acl":{"read":["owner"],"write":["owner"]}}]}' "$B/act/$p/%7Bid%7D:run/props"
  base="$p"; CH="$BH"
  # count_cap_cell WANT HOW WHAT OPEN: the write $d.HOW, called by $CH, at an absent and a hidden object below $base.
  count_cap_cell() {
    local want="$1" how="$2" what="$3" write="$4" kept="${5:-k}" a h
    n=$((n+1)); a="$base/a-$n"; h="$base/h-$n"
    SH="Authorization: Bearer $(mint "seed$n")"
    seed="{\"a\":\"1\",\"\$policy\":{\"read\":[\"owner\"],\"write\":[\"$write\"],\"delete\":[\"owner\"]}}"
    code "[$p] seed a hidden object ($what)" 201 -X PUT -H "$SH" -H "$JA" -d "$seed" "$B/act/$h"
    code "[$p] control: bob cannot read it ($what)" 404 -H "$BH" "$B/act/$h"
    sed "s|@P@|$a|g" "$d.$how" >"$d.a"; sed "s|@P@|$h|g" "$d.$how" >"$d.h"
    free="$(cap_answer "act/$a:run" -X POST -H "$CH" -H 'Content-Type: text/plain' --data-binary "@$d.a" | sed "s|$a|{p}|g")"
    case "$kept" in k) want_sub "[$p] the absent path is $want ($what)" "\"restact_code\":\"$want\"" "$free" ;;
      *) want_sub "[$p] the absent path is $want ($what)" "ERR:$want:" "$free" ;; esac
    got="$(cap_answer "act/$h:run" -X POST -H "$CH" -H 'Content-Type: text/plain' --data-binary "@$d.h" | sed "s|$h|{p}|g")"
    same_val "[$p] the hidden object answers as the absent path ($what)" "$free" "$got"
    nbody "[$p] the refused write leaves no $kept at the hidden object ($what)" "\"$kept\":" -H "$SH" "$B/act/$h"
    if [ "$kept" = k ]; then code "[$p] nothing is stored at the absent path ($what)" 404 -H "$BH" "$B/act/$a"
    else nbody "[$p] nor at the absent path ($what)" "\"$kept\":" -H "$BH" "$B/act/$a"; fi
  }
  # The object cap is 1 MiB; with its 204-byte owner, k alone fits and k with the subject in sec does not.
  python3 - "$d" "$((1048576 - ${#sub} - 100))" <<'PY'
import sys
d, k = sys.argv[1], "x" * int(sys.argv[2])
big = "x" * (1 << 20)
for how, text in {
    "set": "set k " + big,
    "setat": "setat @P@ k " + big,
    "setsubject": "multi\nset k %s\nsetsubject sec" % k,
}.items():
    open("%s.%s" % (d, how), "w").write(text)
PY
  count_cap_cell object-too-large set "oversized set" owner
  count_cap_cell object-too-large setat "oversized set-at on the bound object" owner
  # The probe's multi reports a refused write in its answer and commits the rest: k, so bob then holds one.
  count_cap_cell object-too-large setsubject "oversized set-subject" public sec
  for how in 1 2; do
    code "[$p] bob fills the limit ($how)" 201 -X PUT -H "$BH" -H "$JA" -d '{"a":"1"}' "$B/act/$p-fill/$how"
  done
  printf 'set k v' >"$d.set"; printf 'setat @P@ k v' >"$d.setat"; printf 'setsubject k' >"$d.setsubject"
  count_cap_cell quota set "set at the limit" owner
  count_cap_cell quota setat "set-at on the bound object at the limit" owner
  count_cap_cell quota setsubject "set-subject at the limit" owner
  # The verb runs as bob, its owner, for a caller who holds nothing: bob's limit answers.
  base="$p-own"; CH="Authorization: Bearer $(mint carol)"
  code "[$p] bob deploys a runs_as=owner probe" 201 -X POST -H "$BH" -H 'Content-Type: application/wasm' --data-binary @"$OBJ_PROBE" "$B/act/modules?verb=$base/%7Bid%7D:run&kind=action&exec=public&object=allow&runs_as=owner&$WALL"
  count_cap_cell quota set "a runs_as=owner set at the owner's limit" owner
  rm -f "$d".*
}

cas_and_self_path_matrix() {
  local p="$1"
  parsed_cap_matrix "$p"

  say "[$p] data-plane atomic If-Match + ADR-0148 ETag"
  code "[$p] initial PUT box/1"            201 -X PUT -H "$JA" --data '{"v":"1"}' "$B/act/box/1"
  local et; et="$(etag_of "$B/act/box/1")"
  [ -n "$et" ] && ok "[$p] object carries an ETag ($et)" || bad "[$p] no ETag on object"
  code "[$p] matching If-Match commits"    204 -X PUT -H "$JA" -H "If-Match: $et" --data '{"v":"2"}' "$B/act/box/1"
  code "[$p] stale If-Match → 412"         412 -X PUT -H "$JA" -H "If-Match: $et" --data '{"v":"3"}' "$B/act/box/1"
  body "[$p] refused write left state"     '"v":"2"' "$B/act/box/1"
  code "[$p] If-Match:* on existing → 204" 204 -X PUT -H "$JA" -H 'If-Match: *' --data '{"v":"4"}' "$B/act/box/1"
  code "[$p] If-Match:* on absent → 412"   412 -X PUT -H "$JA" -H 'If-Match: *' --data '{"v":"x"}' "$B/act/absent/1"
  code "[$p] conditional DELETE stale → 412" 412 -X DELETE -H 'If-Match: "deadbeef"' "$B/act/box/1"
  local et2; et2="$(etag_of "$B/act/box/1")"
  code "[$p] conditional DELETE match → 204" 204 -X DELETE -H "If-Match: $et2" "$B/act/box/1"

  local PA='{"read":["public"],"write":["owner"],"delete":["owner"]}' PB='{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}'
  local t0 t1 t2 b0 b1 hd g
  code "[$p] seed pe/1" 201 -X PUT -H "$JA" --data '{"a":"1"}' "$B/act/pe/1"
  t0="$(etag_of "$B/act/pe/1")"; b0="$(curl -gs "$B/act/pe/1")"
  code "[$p] \$policy-only PUT" 204 -X PUT -H "$JA" --data '{"$policy":'"$PA"'}' "$B/act/pe/1"
  t1="$(etag_of "$B/act/pe/1")"; b1="$(curl -gs "$B/act/pe/1")"
  [ "$b0" = "$b1" ] && ok "[$p] the body is byte-identical after a \$policy write" || bad "[$p] body changed ($b0 vs $b1)"
  [ -n "$t0" ] && [ -n "$t1" ] && [ "$t0" != "$t1" ] && ok "[$p] ADR-0148: a \$policy write changed the ETag" || bad "[$p] ADR-0148: ETag unchanged ($t0 -> $t1)"
  code "[$p] ADR-0148: member PUT with the pre-policy tag -> 412" 412 -X PUT -H "$JA" -H "If-Match: $t0" --data '{"a":"2"}' "$B/act/pe/1"
  body "[$p] the refused member write left a" '"a":"1"' "$B/act/pe/1"
  code "[$p] ADR-0148: \$policy PUT with the pre-policy tag -> 412" 412 -X PUT -H "$JA" -H "If-Match: $t0" --data '{"$policy":'"$PB"'}' "$B/act/pe/1"
  g="$(curl -gs "$B/act/pe/1?meta=policy&raw=1")"
  case "$g" in *sub:bob*) bad "[$p] ADR-0148: the refused \$policy write was applied ($g)";; *'"write"'*) ok "[$p] the refused \$policy write left the policy";; *) bad "[$p] could not read raw policy ($g)";; esac
  code "[$p] ADR-0148: DELETE with the pre-policy tag -> 412" 412 -X DELETE -H "If-Match: $t0" "$B/act/pe/1"
  code "[$p] the refused DELETE left the object" 200 "$B/act/pe/1"
  code "[$p] member PUT with the current tag -> 204" 204 -X PUT -H "$JA" -H "If-Match: $t1" --data '{"a":"2"}' "$B/act/pe/1"
  t2="$(etag_of "$B/act/pe/1")"
  hd="$(curl -gs -o /dev/null -D - "$B/act/pe/1?meta=policy&raw=1" | tr -d '\r')"
  case "$hd" in *HTTP*' 200'*) ok "[$p] ?meta=policy&raw=1 answers 200";; *) bad "[$p] ?meta=policy&raw=1 did not answer 200 ($hd)";; esac
  case "$(printf '%s' "$hd" | tr 'A-Z' 'a-z')" in *$'\netag:'*) bad "[$p] ADR-0148: ?meta=policy carries an ETag";; *) ok "[$p] ?meta=policy carries no ETag";; esac
  code "[$p] ADR-0148: the safe sequence's \$policy PUT with If-Match -> 204" 204 -X PUT -H "$JA" -H "If-Match: $t2" --data '{"$policy":'"$PB"'}' "$B/act/pe/1"
  code "[$p] ADR-0148: the same tag is stale after that \$policy write -> 412" 412 -X PUT -H "$JA" -H "If-Match: $t2" --data '{"$policy":'"$PA"'}' "$B/act/pe/1"

  say "[$p] racing conditional writers + If-None-Match:* + DELETE/GET preconditions"
  code "[$p] seed race/1" 201 -X PUT -H "$JA" --data '{"v":"0"}' "$B/act/race/1"
  local ret c1 c2 f1 f2 pid1 pid2 pair
  ret="$(etag_of "$B/act/race/1")"
  f1="$RUN_DIR/cas-race1.$$"; f2="$RUN_DIR/cas-race2.$$"
  curl -gs -o /dev/null -w '%{http_code}' -X PUT -H "$JA" -H "If-Match: $ret" --data '{"v":"A"}' "$B/act/race/1" >"$f1" & pid1=$!
  curl -gs -o /dev/null -w '%{http_code}' -X PUT -H "$JA" -H "If-Match: $ret" --data '{"v":"B"}' "$B/act/race/1" >"$f2" & pid2=$!
  wait "$pid1"; wait "$pid2"
  c1="$(cat "$f1")"; c2="$(cat "$f2")"; rm -f "$f1" "$f2"
  pair="$(printf '%s\n%s\n' "$c1" "$c2" | sort | tr '\n' ' ')"
  case "$pair" in "204 412 ") ok "[$p] exactly one writer won (codes: $c1 $c2)";; *) bad "[$p] racing conditional writers not {204,412} — got $c1 $c2";; esac

  code "[$p] create-only PUT on absent → 201"   201 -X PUT -H "$JA" -H 'If-None-Match: *' --data '{"v":"1"}' "$B/act/co/1"
  code "[$p] create-only PUT on existing → 412" 412 -X PUT -H "$JA" -H 'If-None-Match: *' --data '{"v":"2"}' "$B/act/co/1"
  body "[$p] refused create-only left state"    '"v":"1"' "$B/act/co/1"
  code "[$p] create-only blob PUT on absent → 201"   201 -X PUT -H 'Content-Type: application/octet-stream' -H 'If-None-Match: *' --data-binary 'first' "$B/act/co/blob"
  code "[$p] create-only blob PUT on existing → 412" 412 -X PUT -H 'Content-Type: application/octet-stream' -H 'If-None-Match: *' --data-binary 'second' "$B/act/co/blob"
  local cn=8 cdir ci cwin=0 cref=0 cc cpids=()
  cdir="$(mktemp -d "${TMPDIR:-/tmp}/cas-co.XXXXXX")"
  for ci in $(seq 1 "$cn"); do
    curl -gs -o /dev/null -w '%{http_code}' -X PUT -H "$JA" -H 'If-None-Match: *' --data "{\"w\":\"w$ci\"}" "$B/act/co/race" >"$cdir/$ci" &
    cpids+=("$!")
  done
  wait "${cpids[@]}"
  for ci in $(seq 1 "$cn"); do cc="$(cat "$cdir/$ci")"; case "$cc" in 201) cwin=$((cwin+1));; 412) cref=$((cref+1));; esac; done
  rm -rf "$cdir"
  [ "$cwin" = 1 ] && [ "$cref" = $((cn-1)) ] \
    && ok "[$p] $cn racing create-only PUTs: one 201, $((cn-1)) × 412" \
    || bad "[$p] racing create-only PUTs not 1×201 + $((cn-1))×412 — got $cwin×201, $cref×412"

  code "[$p] seed dl/1"                                   201 -X PUT -H "$JA" --data '{"v":"keep"}' "$B/act/dl/1"
  code "[$p] DELETE If-None-Match:* on existing → 412"    412 -X DELETE -H 'If-None-Match: *' "$B/act/dl/1"
  body "[$p] the refused DELETE left the object"          '"v":"keep"' "$B/act/dl/1"
  code "[$p] seed dl/blob"                                201 -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'bytes' "$B/act/dl/blob"
  local bet; bet="$(etag_of "$B/act/dl/blob")"
  [ -n "$bet" ] && ok "[$p] binary value carries an ETag ($bet)" || bad "[$p] no ETag on binary value"
  code "[$p] DELETE with the binary GET ETag → 204"       204 -X DELETE -H "If-Match: $bet" "$B/act/dl/blob"
  code "[$p] GET If-Match on an absent object → 404"      404 -H 'If-Match: "x"' "$B/act/dl/absent"
  code "[$p] GET If-None-Match:* on existing → 304"       304 -H 'If-None-Match: *' "$B/act/dl/1"

  if need_js "[$p] verb-tier CAS + self-path"; then
    say "[$p] read your writes"
    ryw_holder "$p"
    code "[$p] seed ryw/own" 201 -X PUT -H "$JA" --data '{"p":"v1"}' "$B/act/ryw/own"
    code "[$p] deploy ryw/own:run" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$RYW_SWAP" "$B/act/modules?verb=ryw/own:run&kind=action&lang=text/javascript&$WALL"
    exact "[$p] get and get-at(self) see the call's own swap" 'v2|v2' -X POST --data go "$B/act/ryw/own:run"
    body "[$p] a set computed from that get is stored" '"p":"v2x"' "$B/act/ryw/own"
    say "[$p] verb-tier CAS via obj.setAtIf + concurrency + policy write storm"
    code "[$p] deploy cas:swap"   201 -X POST -H 'Content-Type: text/javascript' --data-binary "$CAS_SWAP"   "$B/act/modules?verb=cas:swap&kind=action&lang=text/javascript&$WALL"
    code "[$p] deploy cas:append" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$CAS_APPEND" "$B/act/modules?verb=cas:append&kind=action&lang=text/javascript&$WALL"
    body "[$p] CAS create-if-absent"        "ok"  -X POST --data '{"exp":null,"val":"A"}' "$B/act/cas:swap"
    body "[$p] cas/slot is A"               '"v":"A"' "$B/act/cas/slot"
    body "[$p] CAS matching-value swap"     "ok"  -X POST --data '{"exp":"A","val":"B"}' "$B/act/cas:swap"
    code "[$p] CAS stale expected → 412"    412   -X POST --data '{"exp":"A","val":"C"}' "$B/act/cas:swap"
    body "[$p] cas/slot still B"            '"v":"B"' "$B/act/cas/slot"
    code "[$p] create-if-absent conflict → 412" 412 -X POST --data '{"exp":null,"val":"Z"}' "$B/act/cas:swap"
    body "[$p] append #1" "len:1" -X POST --data 'x1' "$B/act/cas:append"
    body "[$p] append #2" "len:2" -X POST --data 'x2' "$B/act/cas:append"
    body "[$p] append #3" "len:3" -X POST --data 'x3' "$B/act/cas:append"
    body "[$p] list holds all three" 'x3' "$B/act/cas/list"

    code "[$p] deploy cas:conc" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$CAS_CONC" "$B/act/modules?verb=cas:conc&kind=action&lang=text/javascript&$WALL"
    local n=8 codes bad5xx=0 c got missing="" i
    codes="$(concurrent_posts cas:conc "$n" c)"
    for c in $codes; do case "$c" in 5*) bad5xx=$((bad5xx+1));; esac; done
    [ "$bad5xx" = 0 ] && ok "[$p] $n concurrent obj.setAtIf invocations, no 5xx (codes: $codes)" || bad "[$p] $bad5xx of $n returned 5xx (codes: $codes)"
    got="$(curl -gs "$B/act/cas/conc")"
    for i in $(seq 1 "$n"); do case "$got" in *"c$i"*) ;; *) missing="$missing c$i";; esac; done
    [ -z "$missing" ] && ok "[$p] all $n concurrent appends survived (no lost updates)" || bad "[$p] lost appends:$missing"

    local s1 s2 sp1 sp2 sc1 sc2 spair
    s1="$RUN_DIR/cas-sw1.$$"; s2="$RUN_DIR/cas-sw2.$$"
    curl -gs -o /dev/null -w '%{http_code}' -X POST --data '{"exp":"B","val":"P"}' "$B/act/cas:swap" >"$s1" & sp1=$!
    curl -gs -o /dev/null -w '%{http_code}' -X POST --data '{"exp":"B","val":"Q"}' "$B/act/cas:swap" >"$s2" & sp2=$!
    wait "$sp1"; wait "$sp2"
    sc1="$(cat "$s1")"; sc2="$(cat "$s2")"; rm -f "$s1" "$s2"
    spair="$(printf '%s\n%s\n' "$sc1" "$sc2" | sort | tr '\n' ' ')"
    case "$spair" in "200 412 ") ok "[$p] at most one of two concurrent setAtIf writers succeeded ($sc1 $sc2)";; *) bad "[$p] concurrent setAtIf not {200,412} — got $sc1 $sc2";; esac

    code "[$p] PUT pol/conc with delete=sub:nobody" 201 -X PUT -H "$JA" --data '{"a":"1","$policy":{"read":["public"],"delete":["sub:nobody"]}}' "$B/act/pol/conc"
    code "[$p] DELETE pol/conc denied" 403 -X DELETE "$B/act/pol/conc"
    code "[$p] deploy pol:conc" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$POL_CONC" "$B/act/modules?verb=pol:conc&kind=action&lang=text/javascript&$WALL"
    local pcodes pbad=0
    pcodes="$(concurrent_posts pol:conc "$n" g)"
    for c in $pcodes; do case "$c" in 5*) pbad=$((pbad+1));; esac; done
    [ "$pbad" = 0 ] && ok "[$p] $n concurrent writes to the governed object, no 5xx (codes: $pcodes)" || bad "[$p] $pbad of $n returned 5xx (codes: $pcodes)"
    code "[$p] DELETE still denied after the storm" 403 -X DELETE "$B/act/pol/conc"

    # --- ADR-0080 self-path on the same open host ---
    say "[$p] verb self-path (obj.path(), ADR-0080)"
    code "[$p] deploy sp/{id}:where"   201 -X POST -H 'Content-Type: text/javascript' --data-binary "$WHERE" "$B/act/modules?verb=sp/%7Bid%7D:where&kind=function&lang=text/javascript&$WALL"
    code "[$p] deploy ws/{id}/pages/{id}:deep" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$WHERE" "$B/act/modules?verb=ws/%7Bid%7D/pages/%7Bid%7D:deep&kind=function&lang=text/javascript&$WALL"
    code "[$p] deploy :rootless (unbound)" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$WHERE" "$B/act/modules?verb=:rootless&kind=function&lang=text/javascript&$WALL"
    code "[$p] deploy sp/{id}:nogrant (object=deny)" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$WHERE" "$B/act/modules?verb=sp/%7Bid%7D:nogrant&kind=function&lang=text/javascript&object=deny&$WALL"
    exact "[$p] sp/a1 reads sp/a1" '{"p":"sp/a1"}' "$B/act/sp/a1:where"
    exact "[$p] sp/b2 reads sp/b2" '{"p":"sp/b2"}' "$B/act/sp/b2:where"
    nbody "[$p] the {id} pattern never surfaces" '{id}' "$B/act/sp/a1:where"
    exact "[$p] a multi-segment pattern resolves whole" '{"p":"ws/w1/pages/p3"}' "$B/act/ws/w1/pages/p3:deep"
    exact "[$p] an unbound verb reads null" '{"p":null}' "$B/act/:rootless"
    exact "[$p] object=deny reads null (deny-by-default)" '{"p":null}' "$B/act/sp/a1:nogrant"
    exact "[$p] control: bound + granted reads a path" '{"p":"sp/a1"}' "$B/act/sp/a1:where"

    code "[$p] seed note/n1"          201 -X PUT -H "$JA" --data '{"title":"hello"}' "$B/act/note/n1"
    code "[$p] seed note/n1/blocks/b1" 201 -X PUT -H "$JA" --data '{"text":"one"}' "$B/act/note/n1/blocks/b1"
    code "[$p] seed note/n1/blocks/b2" 201 -X PUT -H "$JA" --data '{"text":"two"}' "$B/act/note/n1/blocks/b2"
    code "[$p] deploy note/{id}:addr" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$ADDR" "$B/act/modules?verb=note/%7Bid%7D:addr&kind=function&lang=text/javascript&$WALL"
    body "[$p] getAt(self) reads the bound object's own property" '"title":"hello"' "$B/act/note/n1:addr"
    body "[$p] query(self + \"/\") scopes the subtree" '"note/n1/blocks/b1"' "$B/act/note/n1:addr"
    body "[$p] …both children"                        '"note/n1/blocks/b2"' "$B/act/note/n1:addr"
    code "[$p] deploy sp/{id}:stamp (action)" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$STAMP" "$B/act/modules?verb=sp/%7Bid%7D:stamp&kind=action&lang=text/javascript&$WALL"
    code "[$p] invoke sp/c3:stamp" 200 -X POST -H 'Content-Type: text/plain' --data 'w1' "$B/act/sp/c3:stamp"
    body "[$p] the action wrote its own concrete path" '"saw":"sp/c3"' "$B/act/witness/w1"

    code "[$p] deploy inner/{id}:report" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$INNER" "$B/act/modules?verb=inner/%7Bid%7D:report&kind=function&lang=text/javascript&$WALL"
    code "[$p] deploy outer/{id}:both"   201 -X POST -H 'Content-Type: text/javascript' --data-binary "$OUTER" "$B/act/modules?verb=outer/%7Bid%7D:both&kind=function&lang=text/javascript&calls=inner/i9:report&$WALL"
    exact "[$p] each frame reports its own bound object" '{"outer":"outer/o7","inner":"inner/i9"}' "$B/act/outer/o7:both"

    code "[$p] deploy acc/{id}:get" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$WHERE" "$B/act/modules?verb=acc/%7Bid%7D:get&kind=function&lang=text/javascript&$WALL"
    exact "[$p] GET /act/acc/x1 dispatches and reads acc/x1" '{"p":"acc/x1"}' "$B/act/acc/x1"

    code "[$p] deploy hk/{id}:onCreate" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$HOOK" "$B/act/modules?verb=hk/%7Bid%7D:onCreate&kind=action&lang=text/javascript&$WALL"
    code "[$p] PUT hk/z1 (fires onCreate)" 201 -X PUT -H "$JA" --data '{"v":"1"}' "$B/act/hk/z1"
    body "[$p] the hook saw hk/z1" '"saw":"hk/z1"' "$B/act/hookwitness"
  fi

  update_matrix "$p"
  get_many_matrix "$p"
}

# ---- Group 2: Atomic-invocation on open host (ADR-0046) -----------------------------------------
TRADE='function invoke(i){ obj.set("gold","10"); obj.setAt("vault/1","holder","alice"); if(String(i)==="boom") throw new Error("abort"); return obj.getAt("vault/1","holder")||"none"; }'
RESV='function invoke(i){ obj.set("a","1"); try { obj.setAt("o/2","@x","v"); return "no-error"; } catch(e){ return String((e&&e.message)||""); } }'
CAS_REFUSED='function invoke(i){ try { obj.setAtIf("cas/refused","v","X",undefined); return "no-error"; } catch(e){ return String((e&&e.message)||""); } }'

# Each verb of a call tree commits or discards its own writes: tree:top fails after its callee committed, tree:catch
# survives a callee that failed, and returns its error code: a refused call would leave the same objects. Every written
# object starts at "old", so a discarded write is read back as a value, not as a 404.
KID='function invoke(i){ obj.setAt("tree/callee-kept","v","new"); return "ok"; }'
KID_FAIL='function invoke(i){ obj.setAt("tree/callee-discarded","v","new"); throw new Error("callee"); }'
TOP='function invoke(i){ obj.setAt("tree/caller-discarded","v","new"); compose("tree:kid",""); throw new Error("after " + obj.getAt("tree/callee-kept","v")); }'
CATCH='function invoke(i){ obj.setAt("tree/caller-kept","v","new"); try { compose("tree:kidfail",""); return "no-error"; } catch(e){ return String(e.message).split("\x01")[2]; } }'
composed_commit_matrix() {
  local p="$1" o
  for o in caller-discarded callee-kept caller-kept callee-discarded; do
    code "[$p] create tree/$o" 201 -X PUT -H "$JA" --data '{"v":"old"}' "$B/act/tree/$o"
  done
  code "[$p] deploy tree:kid" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$KID" "$B/act/modules?verb=tree:kid&kind=action&lang=text/javascript&$WALL"
  code "[$p] deploy tree:kidfail" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$KID_FAIL" "$B/act/modules?verb=tree:kidfail&kind=action&lang=text/javascript&$WALL"
  code "[$p] deploy tree:top" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$TOP" "$B/act/modules?verb=tree:top&kind=action&lang=text/javascript&calls=tree:kid&$WALL"
  code "[$p] deploy tree:catch" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$CATCH" "$B/act/modules?verb=tree:catch&kind=action&lang=text/javascript&calls=tree:kidfail&$WALL"
  body "[$p] the caller fails after its callee committed" "after new" -X POST --data-binary 'go' "$B/act/tree:top"
  body "[$p] the failed caller's own write is discarded" '"v":"old"' "$B/act/tree/caller-discarded"
  body "[$p] the callee's write outlives its caller's failure" '"v":"new"' "$B/act/tree/callee-kept"
  exact "[$p] the caller catches its callee's failure" "script-error" -X POST --data-binary 'go' "$B/act/tree:catch"
  body "[$p] the surviving caller's write is committed" '"v":"new"' "$B/act/tree/caller-kept"
  body "[$p] the failed callee's write is discarded" '"v":"old"' "$B/act/tree/callee-discarded"
}

# A verb's events go out with its commit: the verb that fails sends neither the one before its write nor the one after.
HELD_EV='function invoke(i){ publish("held/topic", String(i)==="boom" ? "lost" : "first"); obj.setAt("held/row","v",String(i)); publish("held/topic", String(i)==="boom" ? "lost" : "second"); if(String(i)==="boom") throw new Error("abort"); return "ok"; }'
held_events_matrix() {
  local p="$1" got="" t
  say "[$p] events wait for the commit at atomic-invocation"
  code "[$p] create held/topic" 201 -X PUT -H "$JA" --data '{"v":"1"}' "$B/act/held/topic"
  code "[$p] deploy held:run" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$HELD_EV" "$B/act/modules?verb=held:run&kind=action&lang=text/javascript&event=allow&$WALL"
  body "[$p] the failing call reached its error" "script-error" -X POST --data-binary 'boom' "$B/act/held:run"
  code "[$p] and stored nothing (404)" 404 "$B/act/held/row"
  exact "[$p] the good call ran" "ok" -X POST --data-binary 'go' "$B/act/held:run"
  # The replay comes with the answer; the later tries are for a busy machine.
  for t in 1 2 3; do
    got="$(curl -gsN -m 5 -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/held/topic" | sed -n 's/^event: *//p' | tr -d '\r' | grep -v '^on' | tr '\n' ' ')"
    case "$got" in *second*) break ;; esac
  done
  [ "$got" = "first second " ] && ok "[$p] only the good call's events went out, in order" || bad "[$p] the topic's events are '$got' (want 'first second ')"
}

atomic_open_matrix() {
  local p="$1" c g
  g="$(curl -gs "$B/.well-known/restact")"
  case "$g" in *'"object-cas"'*) bad "[$p] atomic-invocation discovery must OMIT object-cas: $g" ;; *) ok "[$p] atomic-invocation discovery omits object-cas" ;; esac
  body "[$p] discovery advertises atomic-invocation" '"consistency":"atomic-invocation"' "$B/.well-known/restact"
  body "[$p] atomic-conditional is unaffected" '"atomic-conditional"' "$B/.well-known/restact"
  code "[$p] deploy bank:trade" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$TRADE" "$B/act/modules?verb=bank:trade&kind=action&lang=text/javascript&$WALL"
  c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST --data-binary 'boom' "$B/act/bank:trade")"
  [ "$c" != "200" ] && ok "[$p] trapping invocation surfaces an error (HTTP $c)" || bad "[$p] trap must not return 200"
  code "[$p] bound write discarded with the trap (404)"   404 "$B/act/bank"
  code "[$p] foreign write discarded with the trap (404)" 404 "$B/act/vault/1"
  body "[$p] success returns the buffered foreign read" "alice" -X POST --data-binary 'ok' "$B/act/bank:trade"
  body "[$p] bound write committed"   '"gold":"10"'      "$B/act/bank"
  body "[$p] foreign write committed" '"holder":"alice"' "$B/act/vault/1"

  code "[$p] deploy cas:refused" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$CAS_REFUSED" "$B/act/modules?verb=cas:refused&kind=action&lang=text/javascript&$WALL"
  code "[$p] the invocation itself does not trap (200)" 200 -X POST --data-binary 'go' "$B/act/cas:refused"
  body "[$p] the guest sees unsupported-consistency" "unsupported-consistency" -X POST --data-binary 'go' "$B/act/cas:refused"
  code "[$p] set-at-if wrote nothing (404)" 404 "$B/act/cas/refused"

  ryw_holder "$p"

  code "[$p] deploy resv:probe" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$RESV" "$B/act/modules?verb=resv:probe&kind=action&lang=text/javascript&$WALL"
  body "[$p] the guest sees forbidden" "forbidden" -X POST --data-binary 'go' "$B/act/resv:probe"
  body "[$p] the bound write committed" '"a":"1"' "$B/act/resv"
  code "[$p] the refused @x created no object (404)" 404 "$B/act/o/2"

  composed_commit_matrix "$p"
  held_events_matrix "$p"
  update_atomic_matrix "$p"
  get_many_matrix "$p"
}

# ---- Writes that never create (feature object-update): obj.updateAt/updateAtIf, obj.update_at/update_at_if ------
# The verbs hand every argument through as given, so a cell fails when one is dropped or swapped. A JS `expected` or
# `compare` member that is absent reaches the call as undefined, one that is null as null.
UPD_JS='function invoke(i){ var o=JSON.parse(i);
  try { if(o.op==="at") obj.updateAt(o.path,o.name,o.value); else obj.updateAtIf(o.path,o.name,o.value,o.expected,o.compare); return "ok"; }
  catch(e){ return String((e&&e.message)||e); } }'
# "pos" passes update_at_if positionally, "kw" by keyword, and "omit" leaves out what the input leaves out.
UPD_PY='import json
def invoke(i):
    o = json.loads(i)
    p = o["path"]
    n = o["name"]
    try:
        if o["op"] == "at":
            obj.update_at(p, n, o.get("value"))
        elif o["op"] == "kw":
            obj.update_at_if(compare=o.get("compare"), expected=o.get("expected"), value=o.get("value"), name=n, path=p)
        elif "compare" in o:
            obj.update_at_if(p, n, o.get("value"), o.get("expected"), o["compare"])
        elif "expected" in o:
            obj.update_at_if(p, n, o.get("value"), o["expected"])
        else:
            obj.update_at_if(p, n, o.get("value"))
        return "ok"
    except Exception as e:
        return str(e)'

# upd_deploy LABEL LANG: deploys upd<LANG>:run, the js or py form of the verb above.
upd_deploy() {
  local p="$1" lang="$2" t=text/javascript src="$UPD_JS"
  [ "$lang" = py ] && { t=text/x-python; src="$UPD_PY"; }
  code "[$p] deploy upd$lang:run" 201 -X POST -H "Content-Type: $t" --data-binary "$src" "$B/act/modules?verb=upd$lang:run&kind=action&lang=$t&$WALL"
}
# upd LANG OP PATH NAME [MEMBERS]: one call; MEMBERS is further JSON members, each starting with a comma.
upd() { curl -gs -X POST --data "{\"op\":\"$2\",\"path\":\"$3\",\"name\":\"$4\"${5:-}}" "$B/act/upd$1:run"; }
# upd_is DESC WANT LANG OP PATH NAME [MEMBERS]: "ok" exactly, or an error whose text holds WANT.
upd_is() {
  local d="$1" w="$2" g; shift 2
  g="$(upd "$@")"
  if [ "$w" = ok ]; then same_val "$d" ok "$g"; else want_sub "$d" "$w" "$g"; fi
}

update_cells() {
  local p="$1" lang="$2" r="upd/$2/rec" gone="upd/$2/gone" op kind json
  upd_deploy "$p" "$lang"
  code "[$p] $lang: seed the record" 201 -X PUT -H "$JA" --data '{"k":"old","owner":"ann"}' "$B/act/$r"

  upd_is "[$p] $lang update-at writes an existing object" ok "$lang" at "$r" k ',"value":"new"'
  body "[$p] $lang update-at stored the value under the name" '"k":"new"' "$B/act/$r"
  body "[$p] $lang update-at kept the other property" '"owner":"ann"' "$B/act/$r"
  for kind in 'str:"5"' 'int:5' 'float:2.5' 'bool:true' 'list:[1,2]' 'dict:{"a":[1]}'; do
    json="${kind#*:}"; kind="${kind%%:*}"
    upd_is "[$p] $lang update-at takes a $kind" ok "$lang" at "$r" "v_$kind" ",\"value\":$json"
    body "[$p] $lang update-at stored the $kind as sent" "\"v_$kind\":$json" "$B/act/$r"
  done
  upd_is "[$p] $lang update-at of an absent object is not-found" not-found "$lang" at "$gone" k ',"value":"x"'
  upd_is "[$p] $lang update-at with a null value is invalid-input" invalid-input "$lang" at "$r" k ',"value":null'
  upd_is "[$p] $lang update-at with no value is invalid-input" invalid-input "$lang" at "$r" k
  body "[$p] $lang a refused value left the property" '"k":"new"' "$B/act/$r"
  code "[$p] $lang: seed a read-only object" 201 -X PUT -H "$JA" --data '{"k":"old","$policy":{"read":["public"],"write":["sub:nobody"]}}' "$B/act/upd/$lang/ro"
  upd_is "[$p] $lang update-at without write access is forbidden" forbidden "$lang" at "upd/$lang/ro" k ',"value":"x"'
  code "[$p] $lang: seed a hidden object" 201 -X PUT -H "$JA" --data '{"k":"old","$policy":{"read":["sub:nobody"],"write":["sub:nobody"]}}' "$B/act/upd/$lang/hidden"
  code "[$p] $lang: control, the hidden object cannot be read" 404 "$B/act/upd/$lang/hidden"
  upd_is "[$p] $lang update-at of an object it may not read is not-found" not-found "$lang" at "upd/$lang/hidden" k ',"value":"x"'

  upd_is "[$p] $lang update-at-if writes on a match" ok "$lang" if "$r" k ',"value":"v2","expected":"new"'
  body "[$p] $lang the matched write is stored" '"k":"v2"' "$B/act/$r"
  upd_is "[$p] $lang update-at-if with a stale expected is precondition-failed" precondition-failed "$lang" if "$r" k ',"value":"v3","expected":"new"'
  body "[$p] $lang the refused write left the value" '"k":"v2"' "$B/act/$r"
  upd_is "[$p] $lang update-at-if matches an int" ok "$lang" if "$r" v_int ',"value":6,"expected":5'
  upd_is "[$p] $lang update-at-if: the string 6 is not the int 6" precondition-failed "$lang" if "$r" v_int ',"value":7,"expected":"6"'
  upd_is "[$p] $lang update-at-if matches a dict" ok "$lang" if "$r" v_dict ',"value":{"b":2},"expected":{"a":[1]}'
  body "[$p] $lang the dict swap is stored" '"v_dict":{"b":2}' "$B/act/$r"
  upd_is "[$p] $lang update-at-if with expected not given sets a new property" ok "$lang" if "$r" first ',"value":"a1"'
  upd_is "[$p] $lang ...once" precondition-failed "$lang" if "$r" first ',"value":"a2"'
  upd_is "[$p] $lang update-at-if with a null expected sets a new property" ok "$lang" if "$r" second ',"value":"b1","expected":null'
  upd_is "[$p] $lang ...once" precondition-failed "$lang" if "$r" second ',"value":"b2","expected":null'
  body "[$p] $lang each new property holds its first value" '"first":"a1"' "$B/act/$r"
  body "[$p] $lang ...both of them" '"second":"b1"' "$B/act/$r"
  for op in at if; do
    upd_is "[$p] $lang update-$op on an absent object is not-found" not-found "$lang" "$op" "$gone" k ',"value":"x"'
  done
  upd_is "[$p] $lang update-at-if with an expected on an absent object is not-found" not-found "$lang" if "$gone" k ',"value":"x","expected":"old"'
  code "[$p] $lang nothing was created" 404 "$B/act/$gone"
  upd_is "[$p] $lang update-at-if compares the property that compare names" ok "$lang" if "$r" k ',"value":"by-owner","expected":"ann","compare":"owner"'
  body "[$p] $lang it wrote the name, not the compared property" '"k":"by-owner"' "$B/act/$r"
  body "[$p] $lang the compared property stands" '"owner":"ann"' "$B/act/$r"
  upd_is "[$p] $lang a differing compared property is precondition-failed" precondition-failed "$lang" if "$r" k ',"value":"x","expected":"bob","compare":"owner"'
  upd_is "[$p] $lang a null compare tests the written property" ok "$lang" if "$r" k ',"value":"v4","expected":"by-owner","compare":null'
  upd_is "[$p] $lang update-at-if with a null value is invalid-input" invalid-input "$lang" if "$r" k ',"value":null,"expected":"v4"'
  body "[$p] $lang the property is as last written" '"k":"v4"' "$B/act/$r"
  if [ "$lang" = py ]; then
    upd_is "[$p] py update_at_if takes every argument by keyword" ok py kw "$r" k ',"value":"kw","expected":"ann","compare":"owner"'
    body "[$p] py the keyword call wrote the name" '"k":"kw"' "$B/act/$r"
    upd_is "[$p] py a stale keyword call is precondition-failed" precondition-failed py kw "$r" k ',"value":"x","expected":"nope"'
  fi
}

# ---- Several properties in one read (feature object-get-many, ADR-0237) ----------------------------------------
# The verb answers whether the read equals get-at name by name, the names it gave and the value of k. "write" makes
# three writes first, "repeat" asks for k that many times, and "share" sets the definition's shared value.
GMA_JS='function invoke(i){ var a=JSON.parse(i), one=[], names=a.names, n;
  if (a.share) { obj.set("sh",a.share); return "shared"; }
  if (a.write) { obj.setAt(a.path,"k","new"); obj.setAt(a.path,"added","1"); obj.removeAt(a.path,"gone"); }
  if (a.repeat) { names=[]; for (n=0;n<a.repeat;n++) names.push("k"); }
  else names.filter(function(n,i){ return names.indexOf(n)===i; }).sort().forEach(function(n){ var v=obj.getAt(a.path,n); if(v!==null&&v!==undefined) one.push([n,v]); });
  var many=obj.getManyAt(a.path,names), keys=Object.keys(many);
  var same=a.repeat?"-":JSON.stringify(one)===JSON.stringify(keys.map(function(n){return [n,many[n]];}))?"same":"differs";
  return same+" ["+keys.join(",")+"] k="+many.k; }'
GMA_PY='import json
def invoke(i):
    a = json.loads(i)
    names = a.get("names")
    if a.get("share"):
        obj.set("sh", a["share"])
        return "shared"
    if a.get("write"):
        obj.set_at(a["path"], "k", "new")
        obj.set_at(a["path"], "added", "1")
        obj.remove_at(a["path"], "gone")
    one = {}
    if a.get("repeat"):
        names = ["k"] * a["repeat"]
    else:
        for n in names:
            v = obj.get_at(a["path"], n)
            if v is not None:
                one[n] = v
    many = obj.get_many_at(a["path"], names)
    same = "-" if a.get("repeat") else ("same" if many == one else "differs")
    return same + " [" + ",".join(list(many)) + "] k=" + str(many.get("k", "undefined"))'
GMA_PROPS='[{"name":"inh","inherit":true,"acl":{"read":["public"],"write":["public"]}},{"name":"sh","scope":"shared","acl":{"read":["public"],"write":["public"]}},{"name":"dflt","inherit":true,"default":"d","acl":{"read":["public"],"write":["public"]}},{"name":"hid","acl":{"read":["sub:nobody"],"write":["public"]}}]'
GMA_ALL='"names":["sh","inh","k","dflt","hid","gone","$owner","nosuch","added","k"]'

# gma_is DESC WANT LANG PATH MEMBERS [VERB]: the verb's whole answer.
gma_is() { exact "$1" "$2" -X POST --data "{\"path\":\"$4\",$5}" "$B/act/gma$3:${6:-run}"; }

get_many_cells() {
  local p="$1" lang="$2" g="gma$2" t=text/javascript src="$GMA_JS" r
  [ "$lang" = py ] && { t=text/x-python; src="$GMA_PY"; }
  r="$g/rec"
  code "[$p] deploy $g:run" 201 -X POST -H "Content-Type: $t" --data-binary "$src" "$B/act/modules?verb=$g:run&kind=action&lang=$t&$WALL"
  code "[$p] $lang: declare the properties" 204 -X PUT -H "$JA" -d "{\"dataProperties\":$GMA_PROPS}" "$B/act/$g:run/props"
  code "[$p] $lang: seed the holder of the inherited value" 201 -X PUT -H "$JA" --data '{"inh":"up"}' "$B/act/$g"
  code "[$p] $lang: seed the record" 201 -X PUT -H "$JA" --data '{"k":"old","gone":"g","hid":"h"}' "$B/act/$r"
  gma_is "[$p] $lang: set the shared value" shared "$lang" "$r" '"share":"s"'
  gma_is "[$p] $lang the read equals get-at: stored, inherited, shared and default values, each name once" 'same [dflt,gone,inh,k,sh] k=old' "$lang" "$r" "$GMA_ALL"
  gma_is "[$p] $lang a hidden, a reserved and an unset name are left out" 'same [] k=undefined' "$lang" "$r" '"names":["hid","$owner","nosuch"]'
  gma_is "[$p] $lang no names, no values" 'same [] k=undefined' "$lang" "$r" '"names":[]'
  gma_is "[$p] $lang it shows the verb's own writes as get-at does" 'same [added,dflt,inh,k,sh] k=new' "$lang" "$r" "\"write\":true,$GMA_ALL"
  code "[$p] $lang: seed a hidden object" 201 -X PUT -H "$JA" --data '{"k":"old","$policy":{"read":["sub:nobody"],"write":["sub:nobody"]}}' "$B/act/$g/locked"
  code "[$p] $lang: control, the hidden object cannot be read" 404 "$B/act/$g/locked"
  gma_is "[$p] $lang a hidden object answers nothing" 'same [] k=undefined' "$lang" "$g/locked" '"names":["k","nosuch"]'
  gma_is "[$p] $lang an absent object answers the same" 'same [] k=undefined' "$lang" "$g/absent" '"names":["k","nosuch"]'
  gma_is "[$p] $lang 2048 names are read" '- [k] k=new' "$lang" "$r" '"repeat":2048'
  rw_call "[$p] $lang 2049 names end the call" 422 invalid-input -X POST --data "{\"path\":\"$r\",\"repeat\":2049}" "$B/act/$g:run"
  code "[$p] deploy $g:nogrant (object=deny)" 201 -X POST -H "Content-Type: $t" --data-binary "$src" "$B/act/modules?verb=$g:nogrant&kind=action&lang=$t&object=deny&$WALL"
  gma_is "[$p] $lang object=deny reads nothing" 'same [] k=undefined' "$lang" "$r" '"names":["k"]' nogrant
}

# A value over maxBytes is not parsed, and is named wherever it comes from (ADR-0240).
GMB_JS='function invoke(i){ var a=JSON.parse(i), big=Array(8193).join("y"), m;
  if (a.share) { obj.set("sh",big); return "shared"; }
  if (a.write) { obj.setAt(a.path,"k",big); obj.setAt(a.path,"small","s"); }
  if (!a.max) return Object.keys(obj.getManyAt(a.path,a.names)).join(",");
  m=obj.getManyAt(a.path,a.names,{maxBytes:a.max});
  return "["+Object.keys(m.properties).join(",")+"] tooLarge=["+m.tooLarge.join(",")+"]"; }'
GMB_PY='import json
def invoke(i):
    a = json.loads(i)
    big = "y" * 8192
    if a.get("share"):
        obj.set("sh", big)
        return "shared"
    if a.get("write"):
        obj.set_at(a["path"], "k", big)
        obj.set_at(a["path"], "small", "s")
    if not a.get("max"):
        return ",".join(list(obj.get_many_at(a["path"], a["names"])))
    m = obj.get_many_at(a["path"], a["names"], max_bytes=a["max"])
    return "[" + ",".join(list(m.properties)) + "] tooLarge=[" + ",".join(m.too_large) + "]"'

get_big_cells() {
  local p="$1" lang="$2" g="gmb$2" t=text/javascript src="$GMB_JS" r d="$RUN_DIR/gmb.$$" one many inh
  [ "$lang" = py ] && { t=text/x-python; src="$GMB_PY"; }
  r="$g/rec"
  code "[$p] deploy $g:run" 201 -X POST -H "Content-Type: $t" --data-binary "$src" "$B/act/modules?verb=$g:run&kind=action&lang=$t&$WALL"
  code "[$p] deploy $g:tight (fuel=10000000)" 201 -X POST -H "Content-Type: $t" --data-binary "$src" "$B/act/modules?verb=$g:tight&kind=action&lang=$t&fuel=10000000&$WALL"
  python3 -c 'import json,sys; json.dump({"title": [123456789] * 100000, "k": "v"}, open(sys.argv[1], "w"), separators=(",", ":"))' "$d"
  code "[$p] $lang: seed a small object" 201 -X PUT -H "$JA" --data '{"title":"t","k":"v"}' "$B/act/$g/small"
  code "[$p] $lang: seed an object with a 1 MB list" 201 -X PUT -H "$JA" --data-binary "@$d" "$B/act/$g/big"
  rm -f "$d"
  one="{\"path\":\"$g/small\",\"names\":[\"title\",\"k\"]}"; many="{\"path\":\"$g/big\",\"names\":[\"title\",\"k\"]}"
  exact "[$p] $lang control: 10000000 fuel is enough for a small read" 'k,title' -X POST --data "$one" "$B/act/$g:tight"
  rw_call "[$p] $lang control: without the option the large value ends the call" 429 cpu-budget -X POST --data "$many" "$B/act/$g:tight"
  exact "[$p] $lang maxBytes answers on 10000000 fuel, so the value was not parsed" '[k] tooLarge=[title]' -X POST --data "${many%\}},\"max\":4096}" "$B/act/$g:tight"

  code "[$p] $lang: declare an inherited and a shared property" 204 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"inh","inherit":true,"acl":{"read":["public"],"write":["public"]}},{"name":"sh","scope":"shared","acl":{"read":["public"],"write":["public"]}}]}' "$B/act/$g:run/props"
  inh="$(printf 'x%.0s' $(seq 1 8192))"
  code "[$p] $lang: seed the holder of a large inherited value" 201 -X PUT -H "$JA" --data "{\"inh\":\"$inh\"}" "$B/act/$g"
  code "[$p] $lang: seed the record" 201 -X PUT -H "$JA" --data '{"k":"old"}' "$B/act/$r"
  exact "[$p] $lang: set a large shared value" shared -X POST --data "{\"path\":\"$r\",\"share\":true}" "$B/act/$g:run"
  one="\"path\":\"$r\",\"names\":[\"inh\",\"sh\",\"k\"]"
  exact "[$p] $lang control: without the option all three are read" 'inh,k,sh' -X POST --data "{$one}" "$B/act/$g:run"
  exact "[$p] $lang a large inherited and a large shared value are named" '[k] tooLarge=[inh,sh]' -X POST --data "{$one,\"max\":4096}" "$B/act/$g:run"
  exact "[$p] $lang a value the call has set and holds is measured" '[small] tooLarge=[k]' -X POST --data "{\"path\":\"$r\",\"write\":true,\"names\":[\"k\",\"small\"],\"max\":4096}" "$B/act/$g:run"
}

get_many_matrix() {
  local p="$1"
  say "[$p] several properties in one read (feature object-get-many)"
  body "[$p] discovery advertises object-get-many" '"object-get-many"' "$B/.well-known/restact"
  need_js "[$p] get-many-at from JS" && { get_many_cells "$p" js; get_big_cells "$p" js; }
  if [ "$HAVE_PY" = 1 ]; then get_many_cells "$p" py; get_big_cells "$p" py; else skip "[$p] get_many_at from Python: runner not built"; fi
}

# ---- A removal that compares first (feature object-remove-if): a lease is taken, held and released ----------
RMIF_JS='function invoke(i){ var o=JSON.parse(i);
  try { obj.removeAtIf(o.path,o.name,o.expected,o.compare); return "ok"; }
  catch(e){ return String((e&&e.message)||e); } }'
RMIF_PY='import json
def invoke(i):
    o = json.loads(i)
    try:
        if "compare" in o:
            obj.remove_at_if(o["path"], o["name"], o.get("expected"), o["compare"])
        elif "expected" in o:
            obj.remove_at_if(o["path"], o["name"], o["expected"])
        else:
            obj.remove_at_if(o["path"], o["name"])
        return "ok"
    except Exception as e:
        return str(e)'

# rmif_deploy LABEL LANG: deploys rmif<LANG>:run, the js or py form of the verb above.
rmif_deploy() {
  local p="$1" lang="$2" t=text/javascript src="$RMIF_JS"
  [ "$lang" = py ] && { t=text/x-python; src="$RMIF_PY"; }
  code "[$p] deploy rmif$lang:run" 201 -X POST -H "Content-Type: $t" --data-binary "$src" "$B/act/modules?verb=rmif$lang:run&kind=action&lang=$t&$WALL"
}
# rmif_is DESC WANT LANG PATH NAME [MEMBERS]: "ok" exactly, or an error whose text holds WANT.
rmif_is() {
  local d="$1" w="$2" g
  g="$(curl -gs -X POST --data "{\"path\":\"$4\",\"name\":\"$5\"${6:-}}" "$B/act/rmif$3:run")"
  if [ "$w" = ok ]; then same_val "$d" ok "$g"; else want_sub "$d" "$w" "$g"; fi
}
# unset_in DESC PATH MEMBER: the object answers and does not carry MEMBER.
unset_in() {
  local g; g="$(curl -gs "$B/act/$2")"
  case "$g" in *"\"$3\""*) bad "$1: $g";; *'"other"'*) ok "$1";; *) bad "$1: unexpected record $g";; esac
}

lease_cells() {
  local p="$1" lang="$2" r="rmif/$2/rec" gone="rmif/$2/gone"
  rmif_deploy "$p" "$lang"
  code "[$p] $lang: seed the lease" 201 -X PUT -H "$JA" --data '{"lease":"holder-a","owner":"ann","other":"o"}' "$B/act/$r"
  rmif_is "[$p] $lang another holder's release is precondition-failed" precondition-failed "$lang" "$r" lease ',"expected":"holder-b"'
  rmif_is "[$p] $lang a release that expects no lease is precondition-failed" precondition-failed "$lang" "$r" lease
  body "[$p] $lang the refused releases left the lease" '"lease":"holder-a"' "$B/act/$r"
  rmif_is "[$p] $lang the holder releases" ok "$lang" "$r" lease ',"expected":"holder-a"'
  unset_in "[$p] $lang the lease is gone and the rest stays" "$r" lease
  rmif_is "[$p] $lang a second release is precondition-failed" precondition-failed "$lang" "$r" lease ',"expected":"holder-a"'
  rmif_is "[$p] $lang expected not given matches a lease that is not set" ok "$lang" "$r" lease
  rmif_is "[$p] $lang a null expected matches it too" ok "$lang" "$r" lease ',"expected":null'
  upd_is "[$p] $lang the next holder takes the free lease" ok "$lang" if "$r" lease ',"value":"holder-b"'
  rmif_is "[$p] $lang the former holder cannot release it" precondition-failed "$lang" "$r" lease ',"expected":"holder-a"'
  body "[$p] $lang the next holder keeps it" '"lease":"holder-b"' "$B/act/$r"
  rmif_is "[$p] $lang a differing compared property is precondition-failed" precondition-failed "$lang" "$r" lease ',"expected":"bob","compare":"owner"'
  rmif_is "[$p] $lang a matching compared property removes the name" ok "$lang" "$r" lease ',"expected":"ann","compare":"owner"'
  unset_in "[$p] $lang it removed the name" "$r" lease
  body "[$p] $lang the compared property stands" '"owner":"ann"' "$B/act/$r"
  rmif_is "[$p] $lang an absent object is not-found" not-found "$lang" "$gone" lease
  rmif_is "[$p] $lang an absent object with an expected is not-found" not-found "$lang" "$gone" lease ',"expected":"holder-a"'
  code "[$p] $lang nothing was created" 404 "$B/act/$gone"
  code "[$p] $lang: seed a read-only lease" 201 -X PUT -H "$JA" --data '{"lease":"holder-a","$policy":{"read":["public"],"write":["sub:nobody"]}}' "$B/act/rmif/$lang/ro"
  rmif_is "[$p] $lang a release without write access is forbidden" forbidden "$lang" "rmif/$lang/ro" lease ',"expected":"holder-a"'
  body "[$p] $lang and it stays" '"lease":"holder-a"' "$B/act/rmif/$lang/ro"
  code "[$p] $lang: seed a hidden lease" 201 -X PUT -H "$JA" --data '{"lease":"holder-a","$policy":{"read":["sub:nobody"],"write":["sub:nobody"]}}' "$B/act/rmif/$lang/hidden"
  rmif_is "[$p] $lang an object it may not read is not-found" not-found "$lang" "rmif/$lang/hidden" lease ',"expected":"holder-a"'
  rmif_is "[$p] $lang a reserved name is forbidden" forbidden "$lang" "$r" '$policy'
}

# Events and hooks of remove-at-if, from another object's verb and from the object's own. The frame that removes
# throws afterwards: the removal, its event and its hook stay. A call that removes nothing adds neither.
RMFX_JS='function invoke(i){ var o=JSON.parse(i);
  try { obj.removeAtIf(o.path,o.name,o.expected,o.compare); } catch(e){ return String((e&&e.message)||e); }
  if (o.fail) throw new Error("abort");
  return "ok"; }'
RMFX_HOOK='function invoke(i){ var k=obj.path().split("/").pop(); obj.setAt("rmfxhits",k,String(Number(obj.getAt("rmfxhits",k)||"0")+1)); return "ok"; }'
# rmfx_fired DESC OBJECT COUNT: the object's stream and its hook each saw COUNT changes.
rmfx_fired() {
  local n
  n="$(curl -gsN -m 2 -H 'Accept: text/event-stream' -H 'Last-Event-ID: 0' "$B/act/rmfx/par/$2" 2>/dev/null | grep -c '^event: onChange')"
  same_val "$1: $3 onChange in the stream" "$3" "$n"
  same_val "$1: $3 hook runs" "$3" "$(curl -gs "$B/act/rmfxhits" | jf "$2")"
}
lease_effects() {
  local p="$1" o at t c tag
  say "[$p] remove-at-if: one event and one hook per effective removal"
  code "[$p] seed the holder of an inherited value" 201 -X PUT -H "$JA" --data '{"inh":"up","other":"o"}' "$B/act/rmfx/par"
  code "[$p] seed the hook counter" 201 -X PUT -H "$JA" --data '{"other":"o"}' "$B/act/rmfxhits"
  code "[$p] seed rmfx/par/home" 201 -X PUT -H "$JA" --data '{"other":"o"}' "$B/act/rmfx/par/home"
  code "[$p] deploy rmfx/par/{id}:rel" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$RMFX_JS" "$B/act/modules?verb=rmfx/par/%7Bid%7D:rel&kind=action&lang=text/javascript&$WALL"
  code "[$p] declare the inherited property" 204 -X PUT -H "$JA" --data '{"dataProperties":[{"name":"inh","inherit":true}]}' "$B/act/rmfx/par/%7Bid%7D:rel/props"
  code "[$p] deploy rmfx/par/{id}:onChange" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$RMFX_HOOK" "$B/act/modules?verb=rmfx/par/%7Bid%7D:onChange&kind=action&lang=text/javascript&$WALL"
  for o in away own; do
    at=home; [ "$o" = own ] && at=own
    t="rmfx/par/$o"
    code "[$p] seed $t" 201 -X PUT -H "$JA" --data '{"lease":"me","k":"1","other":"o"}' "$B/act/$t"
    c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST --data "{\"path\":\"$t\",\"name\":\"lease\",\"expected\":\"me\",\"fail\":true}" "$B/act/rmfx/par/$at:rel")"
    [ "$c" != 200 ] && ok "[$p] $o: the call that removes and throws fails (HTTP $c)" || bad "[$p] $o: the throwing call returned 200"
    unset_in "[$p] $o: its removal stays" "$t" lease
    rmfx_fired "[$p] $o: after the removal" "$o" 1

    tag="$(etag_of "$B/act/$t")"
    exact "[$p] $o: a match with the name unset succeeds" ok -X POST --data "{\"path\":\"$t\",\"name\":\"lease\",\"expected\":\"1\",\"compare\":\"k\"}" "$B/act/rmfx/par/$at:rel"
    exact "[$p] $o: an inherited value equal to expected succeeds" ok -X POST --data "{\"path\":\"$t\",\"name\":\"inh\",\"expected\":\"up\"}" "$B/act/rmfx/par/$at:rel"
    body "[$p] $o: a different expected is precondition-failed" precondition-failed -X POST --data "{\"path\":\"$t\",\"name\":\"k\",\"expected\":\"2\"}" "$B/act/rmfx/par/$at:rel"
    [ -n "$tag" ] && same_val "[$p] $o: the three calls left the ETag" "$tag" "$(etag_of "$B/act/$t")" || bad "[$p] $o: no ETag"
    body "[$p] $o: the holder keeps the inherited value" '"inh":"up"' "$B/act/rmfx/par"
    rmfx_fired "[$p] $o: after three calls that removed nothing" "$o" 1

    exact "[$p] $o: a second removal" ok -X POST --data "{\"path\":\"$t\",\"name\":\"k\",\"expected\":\"1\"}" "$B/act/rmfx/par/$at:rel"
    rmfx_fired "[$p] $o: after the second removal" "$o" 2
  done
}

update_matrix() {
  local p="$1"
  say "[$p] writes that never create (feature object-update)"
  body "[$p] discovery advertises object-update" '"object-update"' "$B/.well-known/restact"
  need_js "[$p] update-at from JS" && update_cells "$p" js
  if [ "$HAVE_PY" = 1 ]; then update_cells "$p" py; else skip "[$p] update_at from Python: runner not built"; fi
  body "[$p] discovery advertises object-remove-if" '"object-remove-if"' "$B/.well-known/restact"
  need_js "[$p] remove-at-if from JS" && { lease_cells "$p" js; lease_effects "$p"; }
  if [ "$HAVE_PY" = 1 ]; then lease_cells "$p" py; else skip "[$p] remove_at_if from Python: runner not built"; fi
}

# Under atomic-invocation update-at is held with the frame and update-at-if is refused, as set-at-if is.
UPD_HELD='function invoke(i){ obj.updateAt("upd/held","k","new"); if(String(i)==="boom") throw new Error("abort"); return "ok"; }'
update_atomic_matrix() {
  local p="$1" c
  say "[$p] update-at under atomic-invocation"
  body "[$p] discovery advertises object-update at this level" '"object-update"' "$B/.well-known/restact"
  code "[$p] seed upd/held" 201 -X PUT -H "$JA" --data '{"k":"old"}' "$B/act/upd/held"
  code "[$p] deploy upd:held" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$UPD_HELD" "$B/act/modules?verb=upd:held&kind=action&lang=text/javascript&$WALL"
  c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST --data-binary boom "$B/act/upd:held")"
  [ "$c" != 200 ] && ok "[$p] the trapping call fails (HTTP $c)" || bad "[$p] the trapping call returned 200"
  body "[$p] its held update-at is discarded" '"k":"old"' "$B/act/upd/held"
  code "[$p] the call that returns commits" 200 -X POST --data-binary go "$B/act/upd:held"
  body "[$p] its update-at is stored" '"k":"new"' "$B/act/upd/held"
  upd_deploy "$p" js
  upd_is "[$p] js update-at of an absent object is not-found at the call" not-found js at upd/absent k ',"value":"x"'
  upd_is "[$p] js update-at-if is unsupported-consistency" unsupported-consistency js if upd/held k ',"value":"x","expected":"new"'
  body "[$p] and wrote nothing" '"k":"new"' "$B/act/upd/held"
  code "[$p] nothing was created" 404 "$B/act/upd/absent"
  if [ "$HAVE_PY" = 1 ]; then
    upd_deploy "$p" py
    upd_is "[$p] py update_at_if is unsupported-consistency" unsupported-consistency py if upd/held k ',"value":"x","expected":"new"'
    body "[$p] and py wrote nothing" '"k":"new"' "$B/act/upd/held"
  else skip "[$p] update_at_if from Python: runner not built"; fi
  local disc; disc="$(curl -gs "$B/.well-known/restact")"
  case "$disc" in
    *'"object-remove-if"'*) bad "[$p] object-remove-if is advertised under atomic-invocation";;
    *'"object-update"'*) ok "[$p] object-remove-if is not advertised at this level";;
    *) bad "[$p] discovery did not answer: $disc";;
  esac
  code "[$p] seed a lease" 201 -X PUT -H "$JA" --data '{"lease":"holder-a"}' "$B/act/rmif/held"
  rmif_deploy "$p" js
  rmif_is "[$p] js remove-at-if is unsupported-consistency" unsupported-consistency js rmif/held lease ',"expected":"holder-a"'
  body "[$p] and removed nothing" '"lease":"holder-a"' "$B/act/rmif/held"
  if [ "$HAVE_PY" = 1 ]; then
    rmif_deploy "$p" py
    rmif_is "[$p] py remove_at_if is unsupported-consistency" unsupported-consistency py rmif/held lease ',"expected":"holder-a"'
    body "[$p] and py removed nothing" '"lease":"holder-a"' "$B/act/rmif/held"
  else skip "[$p] remove_at_if from Python: runner not built"; fi
}

# ---- A write refused under a declared `acl` or `final` ends the verb's frame --------------------
# The verbs catch the refusal and go on; `locked` admits no caller and `once` is write-once.
RW_PROPS='[{"name":"locked","acl":{"read":["public"],"write":["sub:nobody"]}},{"name":"once","final":true,"acl":{"read":["public"],"write":["public"]}}]'
RW_JS='function invoke(i){ var w=String(i);
  if (w==="ok") { obj.set("open","1"); return "done"; }
  if (w==="reserved") { try { obj.set("$x","z"); } catch(e){} obj.set("open","1"); return "caught"; }
  obj.set("before","1");
  try { if (w==="locked") obj.set("locked","z"); else obj.set("once","w"); } catch(e){}
  if (w==="spin") { for(;;){} }
  try { obj.set("after","2"); } catch(e){}
  return "caught"; }'
RW_PY='def invoke(i):
    if i == "ok":
        obj.set("open", "1")
        return "done"
    obj.set("before", "1")
    try:
        if i == "locked":
            obj.set("locked", "z")
        else:
            obj.set("once", "w")
    except Exception:
        pass
    try:
        obj.set("after", "2")
    except Exception:
        pass
    return "caught"'

# rw_call <desc> <status> <substring> curl-args: one call, both answers.
rw_call() {
  local d="$1" w="$2" s="$3" g c; shift 3
  g="$(curl -gs -w '\n%{http_code}' "$@")"; c="${g##*$'\n'}"; g="${g%$'\n'*}"
  case "$c:$g" in "$w":*"$s"*) ok "$d (HTTP $c)" ;; *) bad "$d — wanted $w *$s*, got $c '$g'" ;; esac
}

# rw_seed <label> <path>: an object with the write-once property already set.
rw_seed() { code "[$1] seed $2" 201 -X PUT -H "$JA" -d '{"once":"v"}' "$B/act/$2"; }

# rw_dropped <label> <path>: nothing the refused frame buffered was stored.
rw_dropped() {
  body  "[$1] ...$2 keeps its write-once value" '"once":"v"' "$B/act/$2"
  nbody "[$1] ...the write before the refusal is dropped" '"before"' "$B/act/$2"
  nbody "[$1] ...the write after it is not stored" '"after"' "$B/act/$2"
}

rw_deploy() { # rw_deploy <label> <route> <language> <source> [extra]
  code "[$1] deploy $2" 201 -X POST -H "Content-Type: $3" --data-binary "$4" "$B/act/modules?verb=$2&kind=action&lang=$3&${5:-$WALL}"
}

RL_JS='function invoke(i){ switch (i) {
  case "set": obj.set("rl","w"); break; case "setat": obj.setAt("","rl","w"); break;
  case "updat": obj.updateAt("","rl","w"); break; case "remove": obj.remove("rl"); break; case "rmat": obj.removeAt("","rl"); break;
  case "setif": obj.setAtIf("","rl","w",null); break; case "updif": obj.updateAtIf("","rl","w",null); break;
  case "caught": try { obj.set("rl","w"); } catch (e) {} return "went on";
  case "read": return String(obj.get("rl")); } return "wrote"; }'
RL_PY='def invoke(i):
    if i == "set":
        obj.set("rl", "w")
    elif i == "setat":
        obj.set_at("", "rl", "w")
    elif i == "updat":
        obj.update_at("", "rl", "w")
    elif i == "remove":
        obj.remove("rl")
    elif i == "rmat":
        obj.remove_at("", "rl")
    elif i == "setif":
        obj.set_at_if("", "rl", "w", None)
    elif i == "updif":
        obj.update_at_if("", "rl", "w", None)
    elif i == "caught":
        try:
            obj.set("rl", "w")
        except Exception:
            pass
        return "went on"
    elif i == "read":
        return "undefined" if obj.get("rl") is None else "stored"
    return "wrote"'
rootless_write_matrix() { # rootless_write_matrix <inproc|isolation> <conditional|atomic-invocation>
  local p="$1-$2" lang ct src v op ops="set setat updat remove rmat"
  say "[$p] a verb with no object writes none (restactd#2932)"
  # The atomic level refuses a compare-and-swap for every target.
  [ "$2" = conditional ] && ops="$ops setif updif"
  for lang in js py; do
    if [ "$lang" = js ]; then need_js "[$p] root verb cells" || continue; ct=text/javascript; src="$RL_JS"
    else [ "$HAVE_PY" = 1 ] || { skip "[$p] Python root verb cells: runner not built"; continue; }; ct=text/x-python; src="$RL_PY"; fi
    v=":rl$lang"
    code "[$p/$lang] deploy $v" 201 -X POST -H "Content-Type: $ct" --data-binary "$src" "$B/act/modules?verb=$v&kind=action&lang=$ct&$WALL"
    for op in $ops; do
      rw_call "[$p/$lang] $op is forbidden" 403 '"restact_code":"forbidden"' -X POST --data-binary "$op" "$B/act/$v"
    done
    exact "[$p/$lang] a verb that catches the refusal goes on" 'went on' -X POST --data-binary caught "$B/act/$v"
    exact "[$p/$lang] and nothing is stored" 'undefined' -X POST --data-binary read "$B/act/$v"
  done
}

refused_write_matrix() { # refused_write_matrix <inproc|isolation> <conditional|atomic-invocation>
  local p="rw-$1-$2" level="$2" o v lang lbl KID PAR HOOK_RW g c
  say "[$p] a refused declared write ends the frame though the verb catches it"
  need_js "[$p] refused-write matrix" || return 0

  for lang in js py; do
    if [ "$lang" = py ]; then
      [ "$HAVE_PY" = 1 ] || { skip "[$p] Python cells: runner not built"; continue; }
      rw_deploy "$p" "$p/%7Bid%7D:py" text/x-python "$RW_PY"
    else
      rw_deploy "$p" "$p/%7Bid%7D:js" text/javascript "$RW_JS"
      code "[$p] declare the properties" 204 -X PUT -H "$JA" -d "{\"dataProperties\":$RW_PROPS}" "$B/act/$p/%7Bid%7D:js/props"
    fi
    lbl="$p/$lang"
    o="$p/$lang-final"; rw_seed "$lbl" "$o"
    rw_call "[$lbl] a caught final refusal answers 409" 409 '"restact_code":"property-final"' -X POST --data-binary once "$B/act/$o:$lang"
    rw_dropped "$lbl" "$o"
    o="$p/$lang-acl"; rw_seed "$lbl" "$o"
    rw_call "[$lbl] a caught acl refusal answers 403" 403 '"restact_code":"forbidden"' -X POST --data-binary locked "$B/act/$o:$lang"
    rw_dropped "$lbl" "$o"
    rw_call "[$lbl] control: a call with no refusal answers 200" 200 'done' -X POST --data-binary ok "$B/act/$o:$lang"
    body "[$lbl] control: its write is stored" '"open":"1"' "$B/act/$o"
  done

  o="$p/resv"; rw_seed "$p" "$o"
  rw_call "[$p] control: a reserved-name refusal stays catchable" 200 'caught' -X POST --data-binary reserved "$B/act/$o:js"
  body "[$p] control: the verb's own write is stored" '"open":"1"' "$B/act/$o"

  o="$p/spin"; rw_seed "$p" "$o"
  g="$(curl -gs -w '\n%{http_code}' -X POST --data-binary spin "$B/act/$o:js")"; c="${g##*$'\n'}"
  case "$c:$g" in 200:*|409:*|*property-final*) bad "[$p] a limit after the refusal decides the outcome — got $c '${g%$'\n'*}'" ;; *) ok "[$p] a limit after the refusal decides the outcome (HTTP $c)" ;; esac
  rw_dropped "$p" "$o"

  # Composition: only the refused child ends, and only its own buffered writes go.
  KID='function invoke(i){ obj.set("child","1"); obj.setAt(i+"-early","k","1");
    try { obj.set("once","w"); } catch(e){}
    try { obj.setAt(i+"-late","k","1"); } catch(e){}
    return "kid"; }'
  PAR="function invoke(i){ obj.set(\"mine\",\"1\"); var seen=\"none\";
    try { compose(\"$p/c1:kid\", \"$p/c1\"); } catch(e){ seen=String(e.code||e.message); }
    obj.set(\"mine2\",\"2\"); return seen; }"
  o="$p/c1"; rw_seed "$p" "$o"
  rw_deploy "$p" "$p/%7Bid%7D:kid" text/javascript "$KID"
  rw_deploy "$p" "$p/%7Bid%7D:par" text/javascript "$PAR" "calls=$p/c1:kid&$WALL"
  rw_call "[$p] the parent catches its child's property-final and succeeds" 200 'property-final' -X POST --data-binary go "$B/act/$o:par"
  body  "[$p] ...the parent's write before the call is stored" '"mine":"1"' "$B/act/$o"
  body  "[$p] ...and the one after it" '"mine2":"2"' "$B/act/$o"
  nbody "[$p] ...the child's write to the same object is dropped" '"child"' "$B/act/$o"
  # A foreign write that committed before the refusal stays (ADR-0033, ADR-0061).
  if [ "$level" = conditional ]; then
    body "[$p] ...the child's earlier foreign write had committed" '"k":"1"' "$B/act/$o-early"
  else
    code "[$p] ...the child's earlier foreign write is dropped" 404 "$B/act/$o-early"
  fi
  code "[$p] ...the child's later foreign write never lands" 404 "$B/act/$o-late"

  # A write-once refusal found only at commit: the verb it composes sets the property and commits first.
  o="$p/late"
  rw_deploy "$p" "$p/%7Bid%7D:first" text/javascript 'function invoke(i){ obj.set("once","first"); obj.set("child","1"); return "ok"; }'
  rw_deploy "$p" "$p/%7Bid%7D:late" text/javascript "function invoke(i){ obj.set(\"mine\",\"1\"); obj.set(\"once\",\"late\"); compose(\"$o:first\", \"\"); return \"unaware\"; }" "calls=$o:first&$WALL"
  rw_call "[$p] a final refusal found at commit answers 409" 409 '"restact_code":"property-final"' -X POST --data-binary go "$B/act/$o:late"
  body  "[$p] ...the first commit's value stays" '"once":"first"' "$B/act/$o"
  body  "[$p] ...and so does its other write" '"child":"1"' "$B/act/$o"
  nbody "[$p] ...the refused frame's own write is dropped" '"mine"' "$B/act/$o"

  # The same for a shared property, whose value is stored with the definition.
  o="$p/sf/x"
  rw_deploy "$p" "$p/sf/%7Bid%7D:first" text/javascript 'function invoke(i){ obj.set("seal","first"); return "ok"; }'
  rw_deploy "$p" "$p/sf/%7Bid%7D:seen" text/javascript 'function invoke(i){ return "seal=" + obj.get("seal"); }'
  rw_deploy "$p" "$p/sf/%7Bid%7D:late" text/javascript "function invoke(i){ obj.set(\"seal\",\"late\"); compose(\"$o:first\", \"\"); return \"unaware\"; }" "calls=$o:first&$WALL"
  code "[$p] declare a shared final property" 204 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"seal","scope":"shared","final":true,"acl":{"read":["public"],"write":["public"]}}]}' "$B/act/$p/sf/%7Bid%7D:late/props"
  rw_call "[$p] a shared final refusal found at commit answers 409" 409 '"restact_code":"property-final"' -X POST --data-binary go "$B/act/$o:late"
  rw_call "[$p] ...the first commit's shared value stays" 200 'seal=first' -X POST --data-binary go "$B/act/$o:seen"

  # Dropped writes fire no hook; the same write, not refused, does.
  HOOK_RW='function invoke(i){ obj.setAt("rwhit-"+obj.path().split("/").join("-"),"hit","1"); return "ok"; }'
  o="$p/h1"; rw_seed "$p" "$o"
  o="$p/h2"; rw_seed "$p" "$o"
  rw_deploy "$p" "$p/%7Bid%7D:onChange" text/javascript "$HOOK_RW"
  rw_call "[$p] a refused call with a buffered write" 409 'property-final' -X POST --data-binary once "$B/act/$p/h1:js"
  code "[$p] ...fires no onChange" 404 "$B/act/rwhit-$p-h1"
  rw_call "[$p] control: the same verb not refused" 200 'done' -X POST --data-binary ok "$B/act/$p/h2:js"
  code "[$p] control: its write fires onChange" 200 "$B/act/rwhit-$p-h2"
}

# keyed_refusal_matrix <label>: an anonymous key is ignored, so these need a signed-in caller.
keyed_refusal_matrix() {
  local p="rwk-$1" o keyed; local -a A
  A=(-H "Authorization: Bearer $(mint alice)")
  say "[$p] a keyed call stores a declared property's refusal"
  need_js "[$p] keyed refusal" || return 0
  # The replay answers the refusal again though a second run would succeed.
  keyed='function invoke(i){ if (obj.getAt(obj.path()+"-gate","shut")==="1") { try { obj.set("once","w"); } catch(e){} } return "done"; }'
  o="$p/k1"
  code "[$p] seed $o" 201 "${A[@]}" -X PUT -H "$JA" -d '{"once":"v"}' "$B/act/$o"
  code "[$p] shut the gate" 201 "${A[@]}" -X PUT -H "$JA" -d '{"shut":"1"}' "$B/act/$o-gate"
  code "[$p] deploy keyed" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$keyed" "$B/act/modules?verb=$p/%7Bid%7D:keyed&kind=action&lang=text/javascript&$WALL"
  code "[$p] declare the properties" 204 "${A[@]}" -X PUT -H "$JA" -d "{\"dataProperties\":$RW_PROPS}" "$B/act/$p/%7Bid%7D:keyed/props"
  rw_call "[$p] a keyed call answers the refusal" 409 'property-final' "${A[@]}" -X POST -H "Idempotency-Key: $p-key" --data-binary go "$B/act/$o:keyed"
  code "[$p] open the gate" 204 "${A[@]}" -X PUT -H "$JA" -d '{"shut":"0"}' "$B/act/$o-gate"
  rw_call "[$p] its replay answers the stored refusal" 409 'property-final' "${A[@]}" -X POST -H "Idempotency-Key: $p-key" --data-binary go "$B/act/$o:keyed"
  rw_call "[$p] control: a new key runs the verb again" 200 'done' "${A[@]}" -X POST -H "Idempotency-Key: $p-key2" --data-binary go "$B/act/$o:keyed"

  # An `acl` refusal found only at commit: the verb it composes changes whom `prop:keeper` names and commits first.
  o="$p/late"
  code "[$p] seed $o" 201 "${A[@]}" -X PUT -H "$JA" -d '{"keeper":"alice"}' "$B/act/$o"
  code "[$p] deploy hand" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ obj.set("keeper","bob"); return "ok"; }' "$B/act/modules?verb=$p/%7Bid%7D:hand&kind=action&lang=text/javascript&$WALL"
  code "[$p] deploy late" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "function invoke(i){ obj.set(\"mine\",\"1\"); obj.set(\"kept\",\"1\"); compose(\"$o:hand\", \"\"); return \"unaware\"; }" "$B/act/modules?verb=$p/%7Bid%7D:late&kind=action&lang=text/javascript&calls=$o:hand&$WALL"
  code "[$p] declare kept" 204 "${A[@]}" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"kept","acl":{"read":["public"],"write":["prop:keeper"]}}]}' "$B/act/$p/%7Bid%7D:late/props"
  rw_call "[$p] an acl refusal found at commit answers 403" 403 '"restact_code":"forbidden"' "${A[@]}" -X POST --data-binary go "$B/act/$o:late"
  body  "[$p] ...the first commit's write stays" '"keeper":"bob"' "${A[@]}" "$B/act/$o"
  nbody "[$p] ...the refused frame's own write is dropped" '"mine"' "${A[@]}" "$B/act/$o"
}

# object_refusal_matrix <label>: the object itself refuses a held write at the commit. The verb composes one that runs
# as the object's owner and changes the object first. bob calls his own verb; carol calls bob's runs_as=owner one.
object_refusal_matrix() {
  local p="orf-$1" o who verb src; local -a A BO C
  A=(-H "Authorization: Bearer $(mint alice)"); BO=(-H "Authorization: Bearer $(mint bob)"); C=(-H "Authorization: Bearer $(mint carol)")
  say "[$p] a write its object refuses at the commit ends the call"
  need_js "[$p] object refusal" || return 0
  orf_deploy() { # orf_deploy VERB SOURCE EXTRA [auth]
    local v="$1" s="$2" e="$3"; shift 3
    code "[$p] deploy $v" 201 "$@" -X POST -H 'Content-Type: text/javascript' --data-binary "$s" "$B/act/modules?verb=$p/%7Bid%7D:$v&kind=action&lang=text/javascript&exec=public&$e&$WALL"
  }
  orf_deploy change 'function invoke(i){ if (i==="grow") obj.set("more", "x".repeat(600000)); else if (i!=="none") obj.set("editor","nobody"); return "ok"; }' runs_as=owner "${A[@]}"
  src="function invoke(i){ obj.set(\"mine\", i===\"grow\" ? \"y\".repeat(600000) : \"1\"); compose(obj.path()+\":change\", i); return \"unaware\"; }"
  orf_deploy held "$src" 'calls=*:change' "${BO[@]}"
  orf_deploy lent "$src" 'calls=*:change&runs_as=owner' "${BO[@]}"
  orf_cell() { # orf_cell WHAT READ-LIST INPUT STATUS TEXT
    for verb in held lent; do
      o="$p/$1-$verb"
      if [ "$verb" = held ]; then who=("${BO[@]}"); else who=("${C[@]}"); fi
      code "[$p] seed $o" 201 "${A[@]}" -X PUT -H "$JA" -d "{\"editor\":\"bob\",\"\$policy\":{\"read\":[$2],\"write\":[\"owner\",\"prop:editor\"],\"delete\":[\"owner\"]}}" "$B/act/$o"
      rw_call "[$p] $1, $verb" "$4" "$5" "${who[@]}" -X POST -H 'Content-Type: text/plain' --data-binary "$3" "$B/act/$o:$verb"
      if [ "$4" = 200 ]; then body "[$p] ...$verb: its write is stored" '"mine":"1"' "${A[@]}" "$B/act/$o"
      else nbody "[$p] ...$verb: its write is not stored" '"mine"' "${A[@]}" "$B/act/$o"; fi
      case "$3" in
        grow) body "[$p] ...$verb: the change stays" '"more"' "${A[@]}" "$B/act/$o" ;;
        edit) body "[$p] ...$verb: the change stays" '"editor":"nobody"' "${A[@]}" "$B/act/$o" ;;
      esac
    done
  }
  orf_cell narrowed '"public"' edit 403 '"restact_code":"forbidden"'
  orf_cell hides '"owner","prop:editor"' edit 404 '"restact_code":"not-found"'
  orf_cell full '"public"' grow 413 '"restact_code":"object-too-large"'
  orf_cell control '"public"' none 200 unaware
}

# ---- Group 3 & 4 helpers: Remove (ADR-0127) + Object Parity + Atomic Inherit --------------------
JS_RM='function invoke(i){ var w = i.split(" "); if (w[0] === "rm") { obj.remove(w[1]); return "ok"; } obj.removeAt(w[1], w[2]); return "ok"; }'
JS_RMANY='function invoke(){ var n = 0; try { for (; n < 1024; n++) obj.remove("r" + n); obj.remove("last"); return "no-error"; } catch (e) { return n + " " + (String(e.code || e.message).indexOf("object-too-large") >= 0 ? "object-too-large" : e.message); } }'
PY_RM='def invoke(i):
    w = i.split(" ")
    if w[0] == "rm":
        obj.remove(w[1])
        return "ok"
    obj.remove_at(w[1], w[2])
    return "ok"'

run_rm_probe() { curl -gs -X POST -H "$1" -H 'Content-Type: text/plain' --data-binary "$3" "$B/act/$2:wrun"; }

remove_matrix() {
  local p="rm-$1" AH BH A BOB o o2 o3 other g c e1 e2 pol P1 P2 t0 t1 t2
  AH="Authorization: Bearer $(mint alice)"; BH="Authorization: Bearer $(mint bob)"
  A=(-H "$AH"); BOB=(-H "$BH")
  pol='"$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}'
  say "[$p] property removal: put-null-removes + object-remove (Wasm/JS/Py)"
  body "[$p] discovery advertises put-null-removes" '"put-null-removes"' "$B/.well-known/restact"
  body "[$p] discovery advertises object-remove" '"object-remove"' "$B/.well-known/restact"

  o="$p/basic"
  code "[$p] seed $o" 201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1","b":"2","c":"3"}' "$B/act/$o"
  code "[$p] PUT {a:9,b:null} -> 204" 204 "${A[@]}" -X PUT -H "$JA" -d '{"a":"9","b":null}' "$B/act/$o"
  body  "[$p] a was set"            '"a":"9"' "${A[@]}" "$B/act/$o"
  body  "[$p] c is untouched"       '"c":"3"' "${A[@]}" "$B/act/$o"
  nbody "[$p] b is gone"            '"b"'     "${A[@]}" "$B/act/$o"
  nbody "[$p] no null on the wire"  'null'    "${A[@]}" "$B/act/$o"
  code "[$p] null for an absent property -> 204" 204 "${A[@]}" -X PUT -H "$JA" -d '{"nope":null}' "$B/act/$o"
  body "[$p] ...and the object is unchanged" '"c":"3"' "${A[@]}" "$B/act/$o"

  o="$p/allnull"
  code "[$p] all-null PUT on a free path -> 201" 201 "${A[@]}" -X PUT -H "$JA" -d '{"a":null,"b":null}' "$B/act/$o"
  code "[$p] ...creates a readable object" 200 "${A[@]}" "$B/act/$o"
  code "[$p] ...private to alice: bob's read is hidden" 404 "${BOB[@]}" "$B/act/$o"
  code "[$p] ...and so is his write" 404 "${BOB[@]}" -X PUT -H "$JA" -d '{"z":"1"}' "$B/act/$o"
  nbody "[$p] ...which stored nothing" '"z"' "${A[@]}" "$B/act/$o"

  o="$p/last"
  code "[$p] seed $o" 201 "${A[@]}" -X PUT -H "$JA" -d '{"only":"1"}' "$B/act/$o"
  code "[$p] remove the last member -> 204" 204 "${A[@]}" -X PUT -H "$JA" -d '{"only":null}' "$B/act/$o"
  code "[$p] the object is still readable" 200 "${A[@]}" "$B/act/$o"

  o="$p/auth"
  code "[$p] seed $o (public read, owner write)" 201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1","b":"2","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/$o"
  code "[$p] control: bob's set is refused" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"b":"x"}' "$B/act/$o"
  code "[$p] bob's removal is refused" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"b":null}' "$B/act/$o"
  code "[$p] an anonymous removal is refused (M3)" 401 -X PUT -H "$JA" -d '{"b":null}' "$B/act/$o"
  body "[$p] b is still there" '"b":"2"' "${A[@]}" "$B/act/$o"

  o="$p/owner"
  code "[$p] seed $o" 201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/$o"
  code "[$p] \$owner null -> 400" 400 "${A[@]}" -X PUT -H "$JA" -d '{"a":null,"$owner":null}' "$B/act/$o"
  body "[$p] a refused PUT removed nothing" '"a":"1"' "${A[@]}" "$B/act/$o"

  if need_js "[$p] remove: declared-property cells"; then
    o="$p/decl1"
    code "[$p] seed $o" 201 "${A[@]}" -X PUT -H "$JA" -d '{"locked":"x","once":"v","open":"y","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}' "$B/act/$o"
    code "[$p] seed $p/decl2" 201 "${A[@]}" -X PUT -H "$JA" -d '{"k":"1"}' "$B/act/$p/decl2"
    code "[$p] deploy $p/{id}:decl" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "ok"; }' "$B/act/modules?verb=$p/%7Bid%7D:decl&kind=action&lang=text/javascript&exec=public&$WALL"
    code "[$p] declare locked (write: nobody) and once (final)" 204 "${A[@]}" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"locked","acl":{"read":["public"],"write":["sub:nobody"]}},{"name":"once","final":true,"acl":{"read":["public"],"write":["public"]}}]}' "$B/act/$p/%7Bid%7D:decl/props"
    code "[$p] control: a set of the locked property is refused" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"locked":"z"}' "$B/act/$o"
    code "[$p] removing the locked property is refused" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"locked":null}' "$B/act/$o"
    code "[$p] control: a second set of the final property is 409" 409 "${BOB[@]}" -X PUT -H "$JA" -d '{"once":"w"}' "$B/act/$o"
    code "[$p] removing the set final property is 409" 409 "${BOB[@]}" -X PUT -H "$JA" -d '{"once":null}' "$B/act/$o"
    body "[$p] ...named property-final" 'property-final' "${BOB[@]}" -X PUT -H "$JA" -d '{"once":null}' "$B/act/$o"
    code "[$p] a refused member refuses the whole PUT" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"open":null,"locked":null}' "$B/act/$o"
    body "[$p] ...so open is still there" '"open":"y"' "${A[@]}" "$B/act/$o"
    o="$p/decl2"
    code "[$p] removing an unset final property is a no-op" 204 "${A[@]}" -X PUT -H "$JA" -d '{"once":null}' "$B/act/$o"
    code "[$p] ...and it can still be set once" 204 "${A[@]}" -X PUT -H "$JA" -d '{"once":"first"}' "$B/act/$o"
  fi

  o="$p/pol"
  code "[$p] seed $o owner-only" 201 "${A[@]}" -X PUT -H "$JA" -d '{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/$o"
  code "[$p] control: an anonymous read is hidden" 404 "$B/act/$o"
  code "[$p] bob (a non-reader) gets the free-path answer" 404 "${BOB[@]}" -X PUT -H "$JA" -d '{"$policy":null}' "$B/act/$o"
  o2="$p/pol-pub"
  code "[$p] seed $o2 public-read, owner-write" 201 "${A[@]}" -X PUT -H "$JA" -d '{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/$o2"
  code "[$p] bob (a reader) may not remove the policy" 403 "${BOB[@]}" -X PUT -H "$JA" -d '{"$policy":null}' "$B/act/$o2"
  code "[$p] \$policy null by the owner -> 204" 204 "${A[@]}" -X PUT -H "$JA" -d '{"$policy":null}' "$B/act/$o"
  code "[$p] the default applies: the owner reads" 200 "${A[@]}" "$B/act/$o"
  code "[$p] ...another signed-in caller does not" 404 "${BOB[@]}" "$B/act/$o"
  code "[$p] ...nor an anonymous one" 404 "$B/act/$o"

  o3="$p/pol-etag"
  P1='{"read":["public"],"write":["owner"],"delete":["owner"]}'
  P2='{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}'
  code "[$p] seed $o3 with a policy" 201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1","$policy":'"$P1"'}' "$B/act/$o3"
  t0="$(etag_of "${A[@]}" "$B/act/$o3")"
  [ -n "$t0" ] && ok "[$p] $o3 carries an ETag" || bad "[$p] $o3 carries no ETag"
  code "[$p] rewrite the policy (stales the tag)" 204 "${A[@]}" -X PUT -H "$JA" -d '{"$policy":'"$P2"'}' "$B/act/$o3"
  code "[$p] ADR-0148: \$policy null with the pre-rewrite tag -> 412" 412 "${A[@]}" -X PUT -H "$JA" -H "If-Match: $t0" -d '{"$policy":null}' "$B/act/$o3"
  body "[$p] ADR-0148: the refused removal left the policy" 'sub:bob' "${A[@]}" "$B/act/$o3?meta=policy&raw=1"
  t1="$(etag_of "${A[@]}" "$B/act/$o3")"
  code "[$p] \$policy null with the current tag -> 204" 204 "${A[@]}" -X PUT -H "$JA" -H "If-Match: $t1" -d '{"$policy":null}' "$B/act/$o3"
  t2="$(etag_of "${A[@]}" "$B/act/$o3")"
  [ -n "$t2" ] && [ "$t2" != "$t1" ] && ok "[$p] ADR-0148: removing the policy changed the ETag" || bad "[$p] ADR-0148: ETag unchanged ($t1 -> $t2)"

  # Wasm obj-remove-probe
  if [ -f "$RM_PROBE" ]; then
    code "[$p] deploy the probe as $p/{id}:wrun" 201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$RM_PROBE" "$B/act/modules?verb=$p/%7Bid%7D:wrun&kind=action&exec=public&object=allow&$WALL"
    o="$p/v1"; other="$p/v1-other"
    code "[$p] seed $o" 201 -H "$AH" -X PUT -H "$JA" -d "{\"a\":\"1\",\"b\":\"2\",$pol}" "$B/act/$o"
    code "[$p] seed $other" 201 -H "$AH" -X PUT -H "$JA" -d "{\"x\":\"1\",\"y\":\"2\",$pol}" "$B/act/$other"
    g="$(run_rm_probe "$BH" "$o" $'rm a\nget a\nget b')"
    want_sub "[$p] rm answers ok and the read sees it gone" $'ok\n<none>\n2' "$g"
    nbody "[$p] a is gone from the stored object" '"a"' -H "$AH" "$B/act/$o"
    body  "[$p] b is untouched" '"b":"2"' -H "$AH" "$B/act/$o"
    g="$(run_rm_probe "$BH" "$o" 'rm nosuch')"
    want_sub "[$p] removing an unset property succeeds" 'ok' "$g"
    g="$(run_rm_probe "$BH" "$o" "rmat $other x")"
    want_sub "[$p] rmat removes a property of another object" 'ok' "$g"
    nbody "[$p] x is gone from the other object" '"x"' -H "$AH" "$B/act/$other"
    g="$(run_rm_probe "$BH" "$o" "rmat $p/never-created x")"
    want_sub "[$p] rmat on a free path is not-found" 'ERR:not-found' "$g"
    code  "[$p] ...and creates nothing" 404 -H "$BH" "$B/act/$p/never-created"
    g="$(run_rm_probe "$BH" "$o" $'rm $policy\nrmat '"$other"' $owner')"
    want_sub "[$p] policy removal is refused to a verb" 'ERR:forbidden' "$g"
    body  "[$p] ...the stored policy is intact" '"write"' -H "$AH" "$B/act/$o?meta=policy"
    code "[$p] seed $p/ro" 201 -H "$AH" -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/$p/ro"
    code "[$p] seed $p/hidden" 201 -H "$AH" -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/$p/hidden"
    want_sub "[$p] a reader without write is forbidden" 'ERR:forbidden' "$(run_rm_probe "$BH" "$o" "rmat $p/ro a")"
    want_sub "[$p] a non-reader gets not-found" 'ERR:not-found' "$(run_rm_probe "$BH" "$o" "rmat $p/hidden a")"
    body  "[$p] ...nothing was removed from hidden" '"a":"1"' -H "$AH" "$B/act/$p/hidden"
    body  "[$p] ...nor from ro" '"a":"1"' -H "$AH" "$B/act/$p/ro"
    want_sub "[$p] updat on a free path is not-found" 'ERR:not-found' "$(run_rm_probe "$BH" "$o" "updat $p/never-updated x 1")"
    code  "[$p] ...and creates nothing" 404 -H "$AH" "$B/act/$p/never-updated"
    exact "[$p] updat writes a stored object" 'ok' -H "$BH" -X POST -H 'Content-Type: text/plain' --data-binary "updat $other y 7" "$B/act/$o:wrun"
    body  "[$p] ...and the value is stored" '"y":"7"' -H "$AH" "$B/act/$other"
    want_sub "[$p] updatif refuses a compared value that differs" 'ERR:precondition-failed' "$(run_rm_probe "$BH" "$o" "updatif $other z 1 9 y")"
    exact "[$p] updatif writes when the compared property matches" 'ok' -H "$BH" -X POST -H 'Content-Type: text/plain' --data-binary "updatif $other z 1 7 y" "$B/act/$o:wrun"
    body  "[$p] ...z is written" '"z":"1"' -H "$AH" "$B/act/$other"
    body  "[$p] ...the compared property is unchanged" '"y":"7"' -H "$AH" "$B/act/$other"
    # A composed verb commits first, so its delete lands between the root's held update and the root's commit.
    local kept="$p/held-kept" gone="$p/held-gone" dpol='"$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner","sub:bob"]}'
    code "[$p] deploy the probe as $p/{id}:hroot, calling the two objects" 201 -H "$AH" -X POST -H 'Content-Type: application/wasm' --data-binary @"$RM_PROBE" "$B/act/modules?verb=$p/%7Bid%7D:hroot&kind=action&exec=public&object=allow&calls=$kept:wrun,$gone:wrun&$WALL"
    code "[$p] seed $kept" 201 -H "$AH" -X PUT -H "$JA" -d "{\"a\":\"1\",$dpol}" "$B/act/$kept"
    code "[$p] seed $gone" 201 -H "$AH" -X PUT -H "$JA" -d "{\"a\":\"1\",$dpol}" "$B/act/$gone"
    exact "[$p] control: a held update and set, with a composed read, answer ok" $'ok\nok\n1' -H "$BH" -X POST -H 'Content-Type: text/plain' --data-binary "updat $kept a 2"$'\n'"set b 9"$'\n'"call $kept:wrun getat $gone a" "$B/act/$kept:hroot"
    body  "[$p] ...the update is stored" '"a":"2"' -H "$AH" "$B/act/$kept"
    body  "[$p] ...and the held set" '"b":"9"' -H "$AH" "$B/act/$kept"
    rw_call "[$p] a held update whose object a composed verb deleted is a conflict" 409 '"restact_code":"conflict"' -H "$BH" -X POST -H 'Content-Type: text/plain' --data-binary "updat $gone a 2"$'\n'"set b 9"$'\n'"call $gone:wrun delat $gone" "$B/act/$gone:hroot"
    code  "[$p] ...the object is not made again" 404 -H "$AH" "$B/act/$gone"
    code "[$p] seed $p/t1" 201 -H "$AH" -X PUT -H "$JA" -d "{\"a\":\"1\",$pol}" "$B/act/$p/t1"
    code "[$p] seed $p/t2" 201 -H "$AH" -X PUT -H "$JA" -d "{\"a\":\"1\",$pol}" "$B/act/$p/t2"
    c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H "$BH" -H 'Content-Type: text/plain' --data-binary $'rm a\nrmat '"$p/t2"$' a\nfail' "$B/act/$p/t1:wrun")"
    case "$c" in 2??) bad "[$p] fail script returned $c";; *) ok "[$p] a script ending in fail is an error (HTTP $c)";; esac
    body  "[$p] the buffered bound remove was discarded" '"a":"1"' -H "$AH" "$B/act/$p/t1"
    nbody "[$p] the foreign remove-at survived the trap" '"a"' -H "$AH" "$B/act/$p/t2"
    e1="$(etag_of -H "$AH" "$B/act/$o")"
    run_rm_probe "$BH" "$o" 'rm b' >/dev/null
    e2="$(etag_of -H "$AH" "$B/act/$o")"
    if [ -n "$e1" ] && [ "$e1" != "$e2" ]; then ok "[$p] an effective removal moves the ETag"; else bad "[$p] ETag did not move ($e1 -> $e2)"; fi
    code "[$p] removing the last data member keeps the object" 200 -H "$AH" "$B/act/$o"
  elif need_probe "[$p] obj-probe cells"; then
    bad "[$p] $RM_PROBE is not built although $OBJ_PROBE is"
  else
    skip "[$p] Wasm obj-remove-probe cells: example verbs not built"
  fi

  # The names a call's removals hold are bounded by the object's own property limit.
  if need_js "[$p] remove: held-name bound"; then
    code "[$p] deploy $p/{id}:rmany" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$JS_RMANY" "$B/act/modules?verb=$p/%7Bid%7D:rmany&kind=action&lang=text/javascript&exec=public&object=allow&$WALL"
    code "[$p] seed $p/many" 201 "${A[@]}" -X PUT -H "$JA" -d "{\"r0\":\"1\",\"last\":\"1\",$pol}" "$B/act/$p/many"
    exact "[$p] 1,024 removed names are held and the next is object-too-large" '1024 object-too-large' "${BOB[@]}" -X POST -d '' "$B/act/$p/many:rmany"
    nbody "[$p] ...the held removals committed" '"r0"' "${A[@]}" "$B/act/$p/many"
    body  "[$p] ...the refused one removed nothing" '"last":"1"' "${A[@]}" "$B/act/$p/many"
  fi

  # Runner-tier remove cells (JS + Python)
  local t lang runner src rp
  for t in js py; do
    rp="$p/$t"
    if [ "$t" = js ]; then lang=text/javascript; runner="$JS_RUNNER"; src="$JS_RM"
    else lang=text/x-python; runner="$PY_RUNNER"; src="$PY_RM"; fi
    [ -f "$runner" ] || { skip "[$rp] $t runner not built"; continue; }
    code "[$rp] deploy action $rp/{id}:rm" 201 -H "$AH" -X POST -H "Content-Type: $lang" --data-binary "$src" "$B/act/modules?verb=$rp/%7Bid%7D:rm&kind=action&lang=$lang&exec=public&object=allow&$WALL"
    code "[$rp] deploy function $rp/{id}:fn" 201 -H "$AH" -X POST -H "Content-Type: $lang" --data-binary "$src" "$B/act/modules?verb=$rp/%7Bid%7D:fn&kind=function&lang=$lang&exec=public&object=allow&$WALL"
    o="$rp/o"; other="$rp/other"
    code "[$rp] seed $o" 201 -H "$AH" -X PUT -H "$JA" -d "{\"a\":\"1\",\"b\":\"2\",\"once\":\"v\",$pol}" "$B/act/$o"
    code "[$rp] seed $other" 201 -H "$AH" -X PUT -H "$JA" -d "{\"x\":\"1\",\"y\":\"2\",$pol}" "$B/act/$other"
    code "[$rp] seed $rp/hidden" 201 -H "$AH" -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/$rp/hidden"
    code "[$rp] declare once final" 204 -H "$AH" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"once","final":true,"acl":{"read":["public"],"write":["public"]}}]}' "$B/act/$rp/%7Bid%7D:rm/props"
    exact "[$rp] remove of a set property answers ok" 'ok' -H "$BH" -X POST -d 'rm a' "$B/act/$o:rm"
    nbody "[$rp] ...and a later GET shows it gone" '"a"' -H "$AH" "$B/act/$o"
    body  "[$rp] ...b is untouched" '"b":"2"' -H "$AH" "$B/act/$o"
    exact "[$rp] remove-at of a foreign object answers ok" 'ok' -H "$BH" -X POST -d "rmat $other x" "$B/act/$o:rm"
    nbody "[$rp] ...x is gone from the other object" '"x"' -H "$AH" "$B/act/$other"
    body  "[$rp] ...y is untouched" '"y":"2"' -H "$AH" "$B/act/$other"
    code  "[$rp] a non-reader's remove-at is not-found" 404 -H "$BH" -X POST -d "rmat $rp/hidden a" "$B/act/$o:rm"
    body  "[$rp] ...named not-found" '"restact_code":"not-found"' -H "$BH" -X POST -d "rmat $rp/hidden a" "$B/act/$o:rm"
    body  "[$rp] ...nothing was removed from hidden" '"a":"1"' -H "$AH" "$B/act/$rp/hidden"
    body  "[$rp] a function verb is forbidden-side-effect" 'forbidden-side-effect' -H "$BH" -X GET "$B/act/$o:fn?input=rm%20b"
    body  "[$rp] ...and b survived" '"b":"2"' -H "$AH" "$B/act/$o"
    body  "[$rp] a set final property is property-final" 'property-final' -H "$BH" -X POST -d 'rm once' "$B/act/$o:rm"
    body  "[$rp] ...and it is still set" '"once":"v"' -H "$AH" "$B/act/$o"
  done
}

# ---- Object-parity helpers ----
deploy_props() {
  local tok="$1" route="$2" kind="$3" src="$4" props="$5" extra="${6:-}"
  code "deploy $route" 201 -H "Authorization: Bearer $tok" -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$src" "$B/act/modules?verb=$route&kind=$kind&exec=public&lang=text/javascript&$WALL$extra"
  code "declare $route props" 204 -H "Authorization: Bearer $tok" -X PUT -H "$JA" \
    --data "{\"dataProperties\":$props}" "$B/act/$route/props"
}

P448='[{"name":"editor","acl":{"read":["public"],"write":["public"]}},{"name":"doc","acl":{"read":["public"],"write":["prop:editor"]}}]'
TWO='function invoke(i){ var out=[]; if (String(i)!=="solo") { try { obj.set("editor","bob"); out.push("editor:ok"); } catch(e){ out.push("editor:refused"); } }
  try { obj.set("doc", String(i)==="solo" ? "by-alice" : "x"); out.push("doc:ok"); } catch(e){ out.push("doc:refused"); } return out.join(","); }'
P451='[{"name":"sec","inherit":true,"acl":{"read":["owner"],"write":["owner"]}},{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]'
RD='function invoke(i){ return String(obj.get("sec"))+"|"+String(obj.get("pub")); }'
RW='function invoke(i){ obj.set("rwnote","1"); return String(obj.get("pub")); }'
PPUB='[{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]'
VIEW='function invoke(i){ return JSON.stringify({v: obj.get("pub")}); }'
TBIG='function invoke(i){ var o=JSON.parse(i), v=new Array(o.n).fill({a:0}); if (o.path) { obj.setAt(o.path, o.k, v); } else { obj.set(o.k, v); } return "ok"; }'
TJ='function invoke(i){ var o=JSON.parse(i);
  if (o.op==="get"){ var v=obj.get(o.k); return JSON.stringify({t:(v===null||v===undefined)?"none":typeof v, arr:Array.isArray(v), v:(v===undefined?null:v)}); }
  if (o.op==="set"){ obj.set(o.k, o.v); return "ok"; }
  if (o.op==="setat"){ obj.setAt(o.path, o.k, o.v); return "ok"; }
  if (o.op==="setundef"){ obj.set(o.k, undefined); return "ok"; }
  if (o.op==="setnull"){ obj.set(o.k, null); return "ok"; }
  if (o.op==="cas"){ obj.setAtIf(o.path, o.k, o.v, Object.prototype.hasOwnProperty.call(o,"exp") ? o.exp : null); return "ok"; }
  return "?"; }'
BADOP='function invoke(i){ try { if (String(i)==="rem") { obj.remove("x"); } else { obj.set("x","1"); } return "ok"; } catch(e){ return "err:" + (e.code || e.message); } }'
P1106='[{"name":"color","default":"red"},{"name":"tint","default":"blue","inherit":true},{"name":"tally","scope":"shared","default":0}]'
D1106='function invoke(i){ function f(v){ return (v===null||v===undefined)?"none":JSON.stringify(v); }
  var o=[]; ["color","tint","tally"].forEach(function(k){ o.push(k+"="+f(obj.get(k))+"/"+f(obj.getAt("w/1",k))); });
  return o.join(","); }'

# restactd#1273: get-at on the verb's own bound path reads the invocation's buffered writes.
GA_JS='function invoke(i){ var me=obj.path(), g=function(v){ return (v===null||v===undefined)?"none":String(v); };
  if(i==="set"){ obj.set("note","x"); return g(obj.get("note"))+"|"+g(obj.getAt(me,"note")); }
  if(i==="setat"){ obj.setAt(me,"note","y"); return g(obj.getAt(me,"note")); }
  if(i==="rmat"){ obj.removeAt(me,"note"); return g(obj.getAt(me,"note"))+"|"+g(obj.get("note")); }
  if(i==="absent"){ return g(obj.get("note"))+"|"+g(obj.getAt(me,"note")); }
  if(i==="other"){ obj.set("note","bound"); return g(obj.getAt("ga/other","note")); }
  if(i==="aclset"){ try { obj.set("note","x"); } catch(e){} return g(obj.get("note"))+"|"+g(obj.getAt(me,"note")); }
  if(i==="cas2"){ var inc=function(){ var v=obj.getAt(me,"n"), nx=String(Number(v)+1); obj.setAtIf(me,"n",nx,v); return nx; };
    var a=inc(), b=inc(); return a+"|"+b+"|"+g(obj.getAt(me,"n")); }
  return "?"; }'
GA_PY='def g(v):
    if v is None:
        return "none"
    return str(v)
def invoke(i):
    me = obj.path()
    if i == "set":
        obj.set("note", "x")
        return g(obj.get("note")) + "|" + g(obj.get_at(me, "note"))
    if i == "setat":
        obj.set_at(me, "note", "y")
        return g(obj.get_at(me, "note"))
    if i == "rmat":
        obj.remove_at(me, "note")
        return g(obj.get_at(me, "note")) + "|" + g(obj.get("note"))
    if i == "absent":
        return g(obj.get("note")) + "|" + g(obj.get_at(me, "note"))
    if i == "other":
        obj.set("note", "bound")
        return g(obj.get_at("ga/other", "note"))
    if i == "aclset":
        try:
            obj.set("note", "x")
        except Exception as e:
            pass
        return g(obj.get("note")) + "|" + g(obj.get_at(me, "note"))
    if i == "cas2":
        a = str(int(obj.get_at(me, "n")) + 1)
        obj.set_at_if(me, "n", a, obj.get_at(me, "n"))
        b = str(int(obj.get_at(me, "n")) + 1)
        obj.set_at_if(me, "n", b, obj.get_at(me, "n"))
        return a + "|" + b + "|" + g(obj.get_at(me, "n"))
    return "?"'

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

object_parity_suite() { # object_parity_suite <label> <extra-restart-flags...>
  local p="$1"; shift
  local A B_ AH BH J=(-H "$JA")
  A="$(mint alice)"; B_="$(mint bob)"
  AH=(-H "Authorization: Bearer $A"); BH=(-H "Authorization: Bearer $B_")
  need_js "[$p] object parity" || return 0

  say "[$p] object parity: (1) call-time prop: check + (2) inherited bound get + (3) read set"
  deploy_props "$A" "dd:decl" action 'function invoke(i){ return "d"; }' "$P448"
  code "[$p] alice seeds dd/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"editor":"alice","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}' "$B/act/dd/1"
  code "[$p] alice seeds dd/1 doc" 204 "${AH[@]}" -X PUT "${J[@]}" --data '{"doc":"orig"}' "$B/act/dd/1"
  deploy_props "$A" 'dd/{id}:two' action "$TWO" "$P448"
  # A refusal at the call names the property; one at the commit does not.
  local R; R="$(curl -gs -w '\n%{http_code}' "${BH[@]}" -X POST "$B/act/dd/1:two")"
  case "$R" in *"property 'doc'"*$'\n'403) ok "[$p] bob may set editor; the guest is refused on doc at the call";; *) bad "[$p] the guest was not refused on doc — got '$R'";; esac
  body  "[$p] doc did not land" '"doc":"orig"' "${AH[@]}" "$B/act/dd/1"
  code "[$p] alice seeds dd/3" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"editor":"alice","$policy":{"read":["public"],"write":["public"]}}' "$B/act/dd/3"
  code "[$p] alice seeds dd/3 doc" 204 "${AH[@]}" -X PUT "${J[@]}" --data '{"doc":"orig"}' "$B/act/dd/3"
  body  "[$p] control: the stored editor sets doc" 'doc:ok' "${AH[@]}" -X POST --data solo "$B/act/dd/3:two"
  body  "[$p] control: and it landed" 'by-alice' "${AH[@]}" "$B/act/dd/3"

  deploy_props "$A" "ih:decl" action 'function invoke(i){ return "d"; }' "$P451"
  code "[$p] alice seeds the holder ih" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"sec":"S3CRET","pub":"OPEN","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/ih"
  deploy_props "$A" 'ih/{id}:rd' action "$RD" '[{"name":"unrelated"}]'
  code "[$p] alice seeds the child ih/7" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/ih/7"
  body  "[$p] vacuity: data plane shows bob the public inherited value" 'OPEN' "${BH[@]}" "$B/act/ih/7"
  body  "[$p] bob's bound get inherits the public member" 'OPEN' "${BH[@]}" -X POST "$B/act/ih/7:rd"
  code  "[$p] bob's verb on the absent child runs" 200 "${BH[@]}" -X POST "$B/act/ih/8:rd"
  nbody "[$p] bob's bound get on an absent child inherits nothing" 'OPEN' "${BH[@]}" -X POST "$B/act/ih/8:rd"
  nbody "[$p] alice's bound get on an absent child inherits nothing" 'S3CRET' "${AH[@]}" -X POST "$B/act/ih/8:rd"
  code  "[$p] the data plane reads the absent child as 404" 404 "${BH[@]}" "$B/act/ih/8"
  deploy_props "$A" 'ih/{id}:rw' action "$RW" '[{"name":"rwnote"}]'
  body  "[$p] after its own set, bob's bound get inherits the public member" 'OPEN' "${BH[@]}" -X POST "$B/act/ih/9:rw"
  body  "[$p] the committed child shows the inherited value" 'OPEN' "${BH[@]}" "$B/act/ih/9"
  nbody "[$p] bob never reads the owner-only holder member" 'S3CRET' "${BH[@]}" -X POST "$B/act/ih/7:rd"
  body  "[$p] alice reads the owner-only holder member" 'S3CRET' "${AH[@]}" -X POST "$B/act/ih/7:rd"


  # restactd#1273: get-at(self) is the bound get's view: the invocation's own buffered writes, the same gates.
  local ga_lang ga_src ga_t ga_v ga_r ga_cas=1
  case "$p" in */atomic-invocation) ga_cas=0 ;; esac
  code "[$p] seed ga/other" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"note":"theirs","$policy":{"read":["public"],"write":["owner"]}}' "$B/act/ga/other"
  for ga_lang in js py; do
    if [ "$ga_lang" = js ]; then ga_t=text/javascript; ga_src="$GA_JS"; ga_v=ga
    else ga_t=text/x-python; ga_src="$GA_PY"; ga_v=gp; [ "$HAVE_PY" = 1 ] || { skip "[$p] get-at(self) python cells: py runner not built"; continue; }; fi
    say "[$p] get-at on the bound path ($ga_lang)"
    code "[$p] deploy $ga_v/{id}:probe" 201 "${AH[@]}" -X POST -H "Content-Type: $ga_t" --data-binary "$ga_src" "$B/act/modules?verb=$ga_v/%7Bid%7D:probe&kind=action&exec=public&lang=$ga_t&$WALL"
    code "[$p] seed $ga_v/st" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"note":"old","keep":"1"}' "$B/act/$ga_v/st"
    exact "[$p] $ga_lang: set then get-at(self) sees the buffered value" 'x|x' "${AH[@]}" -X POST --data set "$B/act/$ga_v/fresh:probe"
    body  "[$p] $ga_lang: and the commit landed" '"note":"x"' "${AH[@]}" "$B/act/$ga_v/fresh"
    exact "[$p] $ga_lang: set-at(self) then get-at(self) sees the buffered value" 'y' "${AH[@]}" -X POST --data setat "$B/act/$ga_v/fresh2:probe"
    exact "[$p] $ga_lang: remove-at(self) then get-at(self) is absent, as the bound get" 'none|none' "${AH[@]}" -X POST --data rmat "$B/act/$ga_v/st:probe"
    nbody "[$p] $ga_lang: and the removal committed" '"note"' "${AH[@]}" "$B/act/$ga_v/st"
    exact "[$p] $ga_lang: an object never written reads the same through get and get-at(self)" 'none|none' "${AH[@]}" -X POST --data absent "$B/act/$ga_v/never:probe"
    code  "[$p] $ga_lang: and the read created nothing" 404 "${AH[@]}" "$B/act/$ga_v/never"
    # ADR-0061: the comparand is what get-at returns, so two swaps on self in one call both land.
    code "[$p] seed $ga_v/ctr" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"n":"5"}' "$B/act/$ga_v/ctr"
    if [ "$ga_cas" = 1 ]; then
      exact "[$p] $ga_lang: two set-at-if swaps on self in one call both land" '6|7|7' "${AH[@]}" -X POST --data cas2 "$B/act/$ga_v/ctr:probe"
      body  "[$p] $ga_lang: and the second value is stored" '"n":"7"' "${AH[@]}" "$B/act/$ga_v/ctr"
    else
      code "[$p] $ga_lang: set-at-if on self is refused under atomic-invocation" 501 "${AH[@]}" -X POST --data cas2 "$B/act/$ga_v/ctr:probe"
      body "[$p] $ga_lang: and the refused swap stored nothing" '"n":"5"' "${AH[@]}" "$B/act/$ga_v/ctr"
    fi
    exact "[$p] $ga_lang: get-at of a different path reads the store, not the bound buffer" 'theirs' "${AH[@]}" -X POST --data other "$B/act/$ga_v/fresh3:probe"
    # C1: a caller who may write but not read gets the bound get's answer, whatever it buffered.
    code "[$p] seed $ga_v/hid (owner-read, public-write)" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"note":"secret","$policy":{"read":["owner"],"write":["public"],"delete":["owner"]}}' "$B/act/$ga_v/hid"
    ga_r="$(curl -gs "${BH[@]}" -X POST --data aclset "$B/act/$ga_v/hid:probe")"
    case "$ga_r" in
      *x*|*secret*) bad "[$p] $ga_lang: a non-reader's get-at(self) leaked: '$ga_r'" ;;
      "${ga_r%%|*}|${ga_r%%|*}") ok "[$p] $ga_lang: a non-reader gets the same answer from get and get-at(self) ($ga_r)" ;;
      *) bad "[$p] $ga_lang: a non-reader's get and get-at(self) disagree: '$ga_r'" ;;
    esac
    # A fresh copy: the non-reader's write above may have committed.
    code "[$p] seed $ga_v/hid2" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"note":"secret","$policy":{"read":["owner"],"write":["public"],"delete":["owner"]}}' "$B/act/$ga_v/hid2"
    exact "[$p] $ga_lang: control: the owner reads its buffered write through both" 'x|x' "${AH[@]}" -X POST --data aclset "$B/act/$ga_v/hid2:probe"
  done

  case "$p" in isolation/*) ;; *)
    deploy_props "$A" "rs:decl" action 'function invoke(i){ return "d"; }' "$PPUB"
    code "[$p] rs holds FAR"        201 "${AH[@]}" -X PUT "${J[@]}" --data '{"pub":"FAR"}'  "$B/act/rs"
    code "[$p] rs/m holds NEAR"     201 "${AH[@]}" -X PUT "${J[@]}" --data '{"pub":"NEAR"}' "$B/act/rs/m"
    code "[$p] rs/m/c holds no pub" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"1"}'      "$B/act/rs/m/c"
    deploy_props "$A" 'rs/m/c:view' function "$VIEW" "$PPUB" "&produces=$UIJSON"
    local hdrs rs
    hdrs="$(curl -gs -D - -o /dev/null "${AH[@]}" "$B/act/rs/m/c:view")"
    rs="$(printf '%s' "$hdrs" | tr -d '\r' | sed -n 's/^[Rr]estact-[Rr]ead-[Ss]et: //p')"
    [ -n "$rs" ] && ok "[$p] the ui+json response carries a read set ($rs)" || bad "[$p] no Restact-Read-Set header: $hdrs"
    case ", $rs," in *", rs/m/c,"*) ok "[$p] the bound object is recorded";; *) bad "[$p] bound object missing from '$rs'";; esac
    case ", $rs," in *", rs/m,"*) ok "[$p] the holder that supplied the value is recorded";; *) bad "[$p] holder rs/m missing from '$rs'";; esac
    case ", $rs," in *", rs,"*) bad "[$p] a farther ancestor is recorded: '$rs'";; *) ok "[$p] only the supplying holder is recorded";; esac
  ;; esac

  # (4)-(5b) typed values (Rust probe + JS), U+0000 refusal, 65536 doc ceiling
  local cas_ok=1; case "$p" in */atomic-invocation) cas_ok=0 ;; esac
  say "[$p] (4)-(5b) typed property values, U+0000 refusal, document ceiling"
  if need_probe "[$p] obj-probe cells"; then
    code "[$p] deploy tp/{id}:probe" 201 "${AH[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OBJ_PROBE" "$B/act/modules?verb=tp/{id}:probe&kind=action&exec=public&$WALL"
    code "[$p] alice seeds tp/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"n":5,"s":"5","o":{"z":1,"a":2}}' "$B/act/tp/1"
    pr() { curl -gs "${AH[@]}" -X POST --data-binary "$1" "$B/act/tp/1:probe"; }
    prcode() { code "$1" "$2" "${AH[@]}" -X POST --data-binary "$3" "$B/act/tp/1:probe"; }
    exp1() { local g; g="$(pr "$3")"; [ "$g" = "$2" ] && ok "$1" || bad "$1 — wanted '$2', got '$g'"; }
    exp1 "[$p] get of a stored number is json:5" 'json:5' 'gett n'
    exp1 "[$p] get of a stored string \"5\" is text:5" 'text:5' 'gett s'
    exp1 "[$p] get of a stored object is canonical json" 'json:{"a":2,"z":1}' 'gett o'
    exp1 "[$p] get of an absent member is none" '<none>' 'gett nope'
    exp1 "[$p] get-at of a stored number is json:5" 'json:5' 'getatt tp/1 n'
    exp1 "[$p] set of a json number is ok" 'ok' 'setj k2 5'
    body "[$p] and the data plane shows it typed" '"k2":5' "${AH[@]}" "$B/act/tp/1"
    exp1 "[$p] set-at of a json object is ok" 'ok' 'setatj tp/1 k3 {"a":[1]}'
    body "[$p] and the data plane shows it typed" '"k3":{"a":[1]}' "${AH[@]}" "$B/act/tp/1"
    exp1 "[$p] text set of 5 stores string" 'ok' 'set k4 5'
    body "[$p] data plane shows quoted string" '"k4":"5"' "${AH[@]}" "$B/act/tp/1"
    exp1 "[$p] json string stored as string" 'ok' 'setj k5 "abc"'
    exp1 "[$p] reads back as text" 'text:abc' 'gett k5'
    prcode "[$p] set of json null is refused 422" 422 'setj kn null'
    body   "[$p] refusal names invalid-input" 'invalid-input' "${AH[@]}" -X POST --data-binary 'setj kn null' "$B/act/tp/1:probe"
    nbody  "[$p] nothing stored under kn" '"kn"' "${AH[@]}" "$B/act/tp/1"
    prcode "[$p] set of malformed json is refused 422" 422 'setj kb {oops'
    if [ "$cas_ok" = 1 ]; then
      exp1 "[$p] set-at-if typed expected matches" 'ok' 'cas tp/1 n 6 j:5'
      body "[$p] swap landed typed" '"n":6' "${AH[@]}" "$B/act/tp/1"
      prcode "[$p] TEXT expected never matches number (412)" 412 'cas tp/1 n 7 t:6'
      body   "[$p] number unchanged" '"n":6' "${AH[@]}" "$B/act/tp/1"
      prcode "[$p] JSON expected never matches string (412)" 412 'cas tp/1 s 9 j:5'
      exp1 "[$p] text expected matches string" 'ok' 'cas tp/1 s 9 t:5'
      body "[$p] new json value landed" '"s":9' "${AH[@]}" "$B/act/tp/1"
      exp1 "[$p] object expected matches canonically" 'ok' 'cas tp/1 o 1 j:{"z":1,"a":2}'
      prcode "[$p] expected none on present is 412" 412 'cas tp/1 n 1 -'
      exp1 "[$p] expected none on absent creates" 'ok' 'cas tp/1 fresh 1 -'
    fi
  fi

  code "[$p] deploy ty/{id}:js" 201 "${AH[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$TJ" "$B/act/modules?verb=ty/{id}:js&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] alice seeds ty/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"n":5,"s":"abc","sn":"5","o":{"a":[1]},"b":true,"z":{"z":1,"a":2}}' "$B/act/ty/1"
  js() { curl -gs "${AH[@]}" -X POST --data "$1" "$B/act/ty/1:js"; }
  jbody() { local g; g="$(js "$3")"; case "$g" in *"$2"*) ok "$1";; *) bad "$1 — wanted *$2*, got '$g'";; esac; }
  jcode() { code "$1" "$2" "${AH[@]}" -X POST --data "$3" "$B/act/ty/1:js"; }
  jbody "[$p] js obj.get number" '{"t":"number","arr":false,"v":5}' '{"op":"get","k":"n"}'
  jbody "[$p] js obj.get string" '{"t":"string","arr":false,"v":"abc"}' '{"op":"get","k":"s"}'
  jbody "[$p] js obj.get string 5" '{"t":"string","arr":false,"v":"5"}' '{"op":"get","k":"sn"}'
  jbody "[$p] js obj.get boolean" '{"t":"boolean","arr":false,"v":true}' '{"op":"get","k":"b"}'
  jbody "[$p] js obj.get object" '{"t":"object","arr":false,"v":{"a":[1]}}' '{"op":"get","k":"o"}'
  jbody "[$p] js obj.get absent" '"t":"none"' '{"op":"get","k":"nope"}'
  jbody "[$p] js obj.set(k, 5)" 'ok' '{"op":"set","k":"n2","v":5}'
  body  "[$p] data plane number" '"n2":5' "${AH[@]}" "$B/act/ty/1"
  jbody "[$p] js obj.set(k, {a:[1]})" 'ok' '{"op":"set","k":"o2","v":{"a":[1]}}'
  body  "[$p] data plane object" '"o2":{"a":[1]}' "${AH[@]}" "$B/act/ty/1"
  jbody "[$p] js obj.set(k, \"5\")" 'ok' '{"op":"set","k":"s2","v":"5"}'
  body  "[$p] data plane quoted string" '"s2":"5"' "${AH[@]}" "$B/act/ty/1"
  jbody "[$p] js obj.set(k, true)" 'ok' '{"op":"set","k":"b2","v":true}'
  body  "[$p] data plane boolean" '"b2":true' "${AH[@]}" "$B/act/ty/1"
  jcode "[$p] js obj.set undefined -> 422" 422 '{"op":"setundef","k":"u"}'
  body  "[$p] names invalid-input" 'invalid-input' "${AH[@]}" -X POST --data '{"op":"setundef","k":"u"}' "$B/act/ty/1:js"
  jcode "[$p] js obj.set null -> 422" 422 '{"op":"setnull","k":"nl"}'
  body  "[$p] names invalid-input" 'invalid-input' "${AH[@]}" -X POST --data '{"op":"setnull","k":"nl"}' "$B/act/ty/1:js"
  nbody "[$p] neither stored" '"nl"' "${AH[@]}" "$B/act/ty/1"
  if [ "$cas_ok" = 1 ]; then
    jbody "[$p] js setAtIf object canonical match" 'ok' '{"op":"cas","path":"ty/1","k":"z","v":{"w":0},"exp":{"a":2,"z":1}}'
    body  "[$p] swap landed" '"z":{"w":0}' "${AH[@]}" "$B/act/ty/1"
    jcode "[$p] js setAtIf string 5 != number 5 (412)" 412 '{"op":"cas","path":"ty/1","k":"n","v":6,"exp":"5"}'
    jbody "[$p] js setAtIf number 5 == 5" 'ok' '{"op":"cas","path":"ty/1","k":"n","v":6,"exp":5}'
    body  "[$p] number landed" '"n":6' "${AH[@]}" "$B/act/ty/1"
    jcode "[$p] js setAtIf number != string (412)" 412 '{"op":"cas","path":"ty/1","k":"s","v":"x","exp":5}'
  fi

  # U+0000 refusal + 65536 doc ceiling
  code "[$p] alice seeds tp/2" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"1"}' "$B/act/tp/2"
  pnul() { local out; out="$(printf "$2" | curl -gs -w '\n%{http_code}' "${AH[@]}" -X POST --data-binary @- "$B/act/tp/1:probe")"
    case "$out" in *$'\n'422) case "$out" in *invalid-input*) ok "$1";; *) bad "$1 — 422 without invalid-input: '$out'";; esac;; *) bad "$1 — wanted 422, got '$out'";; esac; }
  jnul() { local out; out="$(curl -gs -w '\n%{http_code}' "${AH[@]}" -X POST --data "$2" "$B/act/ty/1:js")"
    case "$out" in *$'\n'422) case "$out" in *invalid-input*) ok "$1";; *) bad "$1 — 422 without invalid-input: '$out'";; esac;; *) bad "$1 — wanted 422, got '$out'";; esac; }
  if need_probe "[$p] obj-probe cells"; then
    pnul "[$p] probe set raw NUL -> 422" 'set kz a\0b'
    pnul "[$p] probe setj \\u0000 -> 422" 'setj kz "a\\u0000b"'
    pnul "[$p] probe set NUL name -> 422" 'set a\0b 1'
    pnul "[$p] probe setj NUL name -> 422" 'setj a\0b 1'
    pnul "[$p] probe set-at NUL -> 422" 'setat tp/2 kz a\0b'
    pnul "[$p] probe set-at-json NUL -> 422" 'setatj tp/2 kz "a\\u0000b"'
    pnul "[$p] probe set-at NUL name -> 422" 'setat tp/2 a\0b 1'
    exp1 "[$p] control: U+0001 accepted" 'ok' 'setj kc "a\u0001b"'
  fi
  jnul "[$p] js obj.set NUL -> 422" '{"op":"set","k":"z","v":"a\u0000b"}'
  jnul "[$p] js obj.set NUL name -> 422" '{"op":"set","k":"a\u0000b","v":1}'
  jnul "[$p] js obj.set nested NUL -> 422" '{"op":"set","k":"z","v":{"a":["\u0000"]}}'
  jnul "[$p] js obj.setAt NUL -> 422" '{"op":"setat","path":"tp/2","k":"z","v":"a\u0000b"}'
  jnul "[$p] js obj.setAt NUL name -> 422" '{"op":"setat","path":"tp/2","k":"a\u0000b","v":1}'
  for o in tp/1 tp/2; do
    need_probe "[$p] obj-probe read" && nbody "[$p] nothing named kz on $o" '"kz"' "${AH[@]}" "$B/act/$o"
    nbody "[$p] no U+0000 on $o" '\u0000' "${AH[@]}" "$B/act/$o"
  done
  nbody "[$p] nothing named z by refused js" '"z":"a' "${AH[@]}" "$B/act/ty/1"
  nbody "[$p] no U+0000 on ty/1" '\u0000' "${AH[@]}" "$B/act/ty/1"
  # After the no-U+0000 reads: the control stores the characters backslash-u0000, which those reads would match.
  if need_probe "[$p] obj-probe cells"; then
    exp1 "[$p] control: backslash-u0000 text accepted" 'ok' 'setj kd "a\\u0000b"'
    body "[$p] control: reads back as text" '"kd":"a\\u0000b"' "${AH[@]}" "$B/act/tp/1"
  fi
  jbody "[$p] control: js backslash-u0000 accepted" 'ok' '{"op":"set","k":"zc","v":"a\\u0000b"}'

  objs() { awk -v n="$1" 'BEGIN{printf "["; for(i=0;i<n;i++) printf "%s{\"a\":0}", (i?",":""); printf "]"}'; }
  local CEIL=65536 IN="$RUN_DIR/ceiling.in" c out o
  code "[$p] deploy ty/{id}:big" 201 "${AH[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$TBIG" "$B/act/modules?verb=ty/{id}:big&kind=action&exec=public&lang=text/javascript&fuel=50000000000&$WALL"
  for o in tp/31 tp/32 tp/33 ty/31 ty/32 ty/33 ty/34; do
    code "[$p] alice seeds $o" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"1"}' "$B/act/$o"
  done
  vref() { local d="$1" url="$2" out; shift 2; out="$(curl -gs -w '\n%{http_code}' "${AH[@]}" -X POST "$@" "$url")"
    case "$out" in *$'\n'422) case "$out" in *invalid-input*) ok "$d";; *) bad "$d — 422 without invalid-input: '${out:0:300}'";; esac;; *) bad "$d — wanted 422, got '${out:0:300}'";; esac; }
  if need_probe "[$p] obj-probe cells"; then
    { printf 'setj kbig '; objs $((CEIL+1)); } >"$IN"
    vref "[$p] probe set 65537 objects -> 422" "$B/act/tp/31:probe" --data-binary @"$IN"
    { printf 'setatj tp/32 kbig '; objs $((CEIL+1)); } >"$IN"
    vref "[$p] probe set-at 65537 objects -> 422" "$B/act/tp/31:probe" --data-binary @"$IN"
    if [ "$cas_ok" = 1 ]; then
      { printf 'cas tp/32 kbig '; objs $((CEIL+1)); printf ' -'; } >"$IN"
      vref "[$p] probe set-at-if 65537 objects -> 422" "$B/act/tp/31:probe" --data-binary @"$IN"
    fi
    # The parsed-size cap is met well below the count ceiling, so the controls stay under it.
    { printf 'setj kok '; objs 18000; } >"$IN"
    out="$(curl -gs "${AH[@]}" -X POST --data-binary @"$IN" "$B/act/tp/33:probe")"
    [ "$out" = ok ] && ok "[$p] control: probe stores 18000 objects" || bad "[$p] control: probe wanted ok, got '${out:0:300}'"
  fi
  vref "[$p] js obj.set 65537 objects -> 422" "$B/act/ty/31:big" --data '{"k":"kbig","n":65537}'
  vref "[$p] js obj.setAt 65537 objects -> 422" "$B/act/ty/31:big" --data '{"path":"ty/32","k":"kbig","n":65537}'
  for o in tp/31 tp/32 ty/31 ty/32; do nbody "[$p] nothing named kbig on $o" '"kbig"' "${AH[@]}" "$B/act/$o"; done
  code "[$p] js obj.set 22000 objects fits" 200 "${AH[@]}" -X POST --data '{"k":"ta","n":22000}' "$B/act/ty/33:big"
  c="$(curl -gs -o /dev/null -w '%{http_code}' "${AH[@]}" -X POST --data '{"k":"tb","n":22000}' "$B/act/ty/33:big")"
  case "$c" in 413) ok "[$p] second 22000 objects refused (HTTP $c)";; *) bad "[$p] second 22000 wanted 413, got $c";; esac
  nbody "[$p] refused second property not stored" '"tb"' "${AH[@]}" "$B/act/ty/33"
  out="$(curl -gs "${AH[@]}" -X POST --data '{"k":"kok","n":18000}' "$B/act/ty/34:big")"
  [ "$out" = ok ] && ok "[$p] control: js stores 18000 objects" || bad "[$p] control: js wanted ok, got '${out:0:300}'"

  # (9) set-at-if for writer who may not read (conditional only)
  if [ "$cas_ok" = 1 ]; then
    local DROPP='{"read":["owner"],"write":["public"],"delete":["owner"]}' OPENP='{"read":["public"],"write":["public"],"delete":["owner"]}'
    say "[$p] (9) set-at-if for a writer who may not read"
    pcas() { code "$1" "$2" "${BH[@]}" -X POST --data-binary "$3" "$B/act/tp/1:probe"; }
    jcas() { code "$1" "$2" "${BH[@]}" -X POST --data "$3" "$B/act/ty/1:js"; }
    need_probe "[$p] obj-probe vacuity" && code "[$p] vacuity: bob runs probe" 200 "${BH[@]}" -X POST --data-binary 'gett nope' "$B/act/tp/1:probe"
    code "[$p] alice creates drop box nr/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data "{\"k\":\"x\",\"\$policy\":$DROPP}" "$B/act/nr/1"
    code "[$p] control: bob cannot read nr/1" 404 "${BH[@]}" "$B/act/nr/1"
    if need_probe "[$p] obj-probe cells"; then
      pcas "[$p] probe: stored value -> 412" 412 'cas nr/1 k "bob" t:x'
      pcas "[$p] probe: wrong value -> 412" 412 'cas nr/1 k "bob" t:zzz'
      pcas "[$p] probe: none -> 412" 412 'cas nr/1 k "bob" -'
    fi
    jcas "[$p] js: stored value -> 412" 412 '{"op":"cas","path":"nr/1","k":"k","v":"bob","exp":"x"}'
    jcas "[$p] js: wrong value -> 412" 412 '{"op":"cas","path":"nr/1","k":"k","v":"bob","exp":"zzz"}'
    jcas "[$p] js: none -> 412" 412 '{"op":"cas","path":"nr/1","k":"k","v":"bob"}'
    body "[$p] stored value never changed" '"k":"x"' "${AH[@]}" "$B/act/nr/1"
    if need_probe "[$p] obj-probe cells"; then
      code "[$p] alice creates nr/2" 201 "${AH[@]}" -X PUT "${J[@]}" --data "{\"k\":\"x\",\"\$policy\":$DROPP}" "$B/act/nr/2"
      code "[$p] control: alice stale -> 412" 412 "${AH[@]}" -X POST --data-binary 'cas nr/2 k "alice" t:zzz' "$B/act/tp/1:probe"
      code "[$p] control: alice match lands" 200 "${AH[@]}" -X POST --data-binary 'cas nr/2 k "alice" t:x' "$B/act/tp/1:probe"
      body "[$p] control: stored" '"k":"alice"' "${AH[@]}" "$B/act/nr/2"
    fi
    deploy_props "$A" "nrf:decl" action 'function invoke(i){ return "d"; }' '[{"name":"f","final":true,"acl":{"read":["public"],"write":["public"]}}]'
    code "[$p] alice creates final drop box nrf" 201 "${AH[@]}" -X PUT "${J[@]}" --data "{\"f\":\"x\",\"\$policy\":$DROPP}" "$B/act/nrf"
    jcas "[$p] js: set final stored value -> 412" 412 '{"op":"cas","path":"nrf","k":"f","v":"bob","exp":"x"}'
    jcas "[$p] js: set final none -> 412" 412 '{"op":"cas","path":"nrf","k":"f","v":"bob"}'
    body "[$p] final value unchanged" '"f":"x"' "${AH[@]}" "$B/act/nrf"
    body "[$p] control: alice told property-final" 'property-final' "${AH[@]}" -X POST --data '{"op":"cas","path":"nrf","k":"f","v":"alice","exp":"x"}' "$B/act/ty/1:js"

    deploy_props "$A" "nrm:decl" action 'function invoke(i){ return "d"; }' '[{"name":"m","acl":{"read":["owner"],"write":["public"]}}]'
    code "[$p] alice creates nrm" 201 "${AH[@]}" -X PUT "${J[@]}" --data "{\"m\":\"x\",\"open\":\"o\",\"\$policy\":$OPENP}" "$B/act/nrm"
    code "[$p] control: bob reads nrm" 200 "${BH[@]}" "$B/act/nrm"
    nbody "[$p] control: not member m" '"m"' "${BH[@]}" "$B/act/nrm"
    if need_probe "[$p] obj-probe cells"; then
      pcas "[$p] probe: member stored -> 412" 412 'cas nrm m "bob" t:x'
      pcas "[$p] probe: member wrong -> 412" 412 'cas nrm m "bob" t:zzz'
      pcas "[$p] probe: member none -> 412" 412 'cas nrm m "bob" -'
    fi
    jcas "[$p] js: member stored -> 412" 412 '{"op":"cas","path":"nrm","k":"m","v":"bob","exp":"x"}'
    jcas "[$p] js: member none -> 412" 412 '{"op":"cas","path":"nrm","k":"m","v":"bob"}'
    body "[$p] member unchanged" '"m":"x"' "${AH[@]}" "$B/act/nrm"
    if need_probe "[$p] obj-probe cells"; then
      pcas "[$p] control: readable member swaps" 200 'cas nrm open "bob" t:o'
      pcas "[$p] control: mismatch -> 412" 412 'cas nrm open "bob2" t:o'
    fi
    code "[$p] alice creates nr/3" 201 "${AH[@]}" -X PUT "${J[@]}" --data "{\"k\":\"x\",\"\$policy\":$DROPP}" "$B/act/nr/3"
    deploy_props "$A" "nrr:go" action 'function invoke(i){ obj.setAtIf("nr/3","k","viaowner","x"); return "ok"; }' '[{"name":"nrrnote"}]' '&runs_as=owner'
    body "[$p] control: runs_as=owner swaps" 'ok' "${BH[@]}" -X POST "$B/act/nrr:go"
    body "[$p] control: landed" '"k":"viaowner"' "${AH[@]}" "$B/act/nr/3"
    if need_probe "[$p] obj-probe cells"; then
      pcas "[$p] probe: none creates at free path" 200 'cas nrfree k "first" -'
      pcas "[$p] probe: second create-if-absent -> 412" 412 'cas nrfree k "second" -'
      body "[$p] first value stands" '"k":"first"' "${BH[@]}" "$B/act/nrfree"
    fi
  fi

  # (7) declared defaults
  say "[$p] (7) declared default applies only to inherit instance member"
  deploy_props "$A" 'w/{id}:dflt' action "$D1106" "$P1106"
  code "[$p] alice seeds w/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{}' "$B/act/w/1"
  R="$(curl -gs "${AH[@]}" -X POST "$B/act/w/1:dflt")"
  case "$R" in *tint=*) ok "[$p] vacuity: verb ran ($R)";; *) bad "[$p] verb output: '$R'";; esac
  case "$R" in *'tint="blue"/"blue"'*) ok "[$p] inherit member reads default";; *) bad "[$p] inherit default missing: '$R'";; esac
  case "$R" in *'color=none/none'*) ok "[$p] non-inherit reads absent";; *) bad "[$p] non-inherit read default: '$R'";; esac
  case "$R" in *'tally=none/none'*) ok "[$p] shared reads absent";; *) bad "[$p] shared read default: '$R'";; esac
  local G; G="$(curl -gs "${AH[@]}" "$B/act/w/1")"
  case "$G" in *'"tint":"blue"'*) ok "[$p] data plane shows inherit default";; *) bad "[$p] data plane lacks inherit default: '$G'";; esac
  case "$G" in *'"color"'*) bad "[$p] data plane shows non-inherit default: '$G'";; *) ok "[$p] data plane shows no non-inherit default";; esac
  local R2; R2="$(curl -gs "${AH[@]}" -X POST "$B/act/w/2:dflt")"
  case "$R2" in *tint=*) ok "[$p] vacuity: verb ran on absent w/2";; *) bad "[$p] absent w/2 output: '$R2'";; esac
  case "$R2" in *'tint=none/'*) ok "[$p] absent object's inherit default reads absent";; *) bad "[$p] absent w/2 read default: '$R2'";; esac
  deploy_props "$A" 'w/{id}:gat' action 'function invoke(i){ var v=obj.getAt("w/3","tint"); return (v===null||v===undefined)?"none":JSON.stringify(v); }' '[{"name":"gatnote"}]'
  exact "[$p] get-at of absent path's inherit default reads absent" 'none' "${AH[@]}" -X POST "$B/act/w/1:gat"
  code "[$p] data plane reads absent w/2 as 404" 404 "${AH[@]}" "$B/act/w/2"
  deploy_props "$A" 'w/{id}:rwd' action 'function invoke(i){ obj.set("rwnote","1"); return JSON.stringify(obj.get("tint")); }' '[{"name":"rwnote"}]'
  exact "[$p] after its own set bound get reads inherit default" '"blue"' "${AH[@]}" -X POST "$B/act/w/4:rwd"

  # (6) corrupt-store fail-closed (restarts on same $DATA; also verifies remove persistence on inproc/conditional)
  say "[$p] (6) unresolvable own policy fails closed on blob PUT and bound set/remove"
  deploy_props "$A" 'cr/{id}:op' action "$BADOP" '[{"name":"unrelated"}]'
  deploy_props "$A" 'cp/{id}:op' action "$BADOP" '[{"name":"unrelated"}]'
  deploy_props "$A" 'co/{id}:op' action "$BADOP" '[{"name":"unrelated"}]'
  code "[$p] alice seeds cr/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"0","$policy":{"read":["public"],"write":["public"]}}' "$B/act/cr/1"
  code "[$p] alice seeds cp/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"0","$policy":{"read":["public"],"write":["public"]}}' "$B/act/cp/1"
  code "[$p] alice seeds co/1" 201 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"0","$policy":{"read":["public"],"write":["public"]}}' "$B/act/co/1"
  body "[$p] vacuity: before edit bob's bound set lands on cr/1" 'ok' "${BH[@]}" -X POST --data set "$B/act/cr/1:op"
  [ -n "$BLOB" ] || { BLOB="$(mktemp "${TMPDIR:-/tmp}/restact-object-parity-blob.XXXXXX")"; printf 'PNG' >"$BLOB"; }

  stop_host
  corrupt_store cr/1 cp/1 co/1 || return
  launch_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" "$@" || return
  for o in cr/1 cp/1 co/1; do
    code "[$p] control: GET $o -> 503" 503 "${BH[@]}" "$B/act/$o"
    code "[$p] control: JSON PUT $o -> 503" 503 "${BH[@]}" -X PUT "${J[@]}" --data '{"x":"9"}' "$B/act/$o"
    code "[$p] blob PUT $o -> 503" 503 "${BH[@]}" -X PUT -H 'Content-Type: image/png' --data-binary @"$BLOB" "$B/act/$o"
    code "[$p] guest sees refusal at call ($o)" 200 "${BH[@]}" -X POST --data set "$B/act/$o:op"
    body "[$p] bound set $o unavailable (stranger)" 'unavailable' "${BH[@]}" -X POST --data set "$B/act/$o:op"
    body "[$p] bound set $o unavailable (owner)" 'unavailable' "${AH[@]}" -X POST --data set "$B/act/$o:op"
    body "[$p] bound remove $o unavailable (stranger)" 'unavailable' "${BH[@]}" -X POST --data rem "$B/act/$o:op"
    body "[$p] bound remove $o unavailable (owner)" 'unavailable' "${AH[@]}" -X POST --data rem "$B/act/$o:op"
  done
}

atomic_inherit_leg() {
  local m="$1" A BOB JS PROPS out st
  need_js "[$m] atomic inherited-holder gate" || return 0
  A=(-H "Authorization: Bearer $(mint alice)")
  BOB=(-H "Authorization: Bearer $(mint bob)")
  JS=(-X POST -H 'Content-Type: text/javascript')
  PROPS='{"dataProperties":[{"name":"sec","inherit":true,"acl":{"read":["owner"],"write":["owner"]}},{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]}'
  say "[$m] Inherited values gated at the holder under atomic-invocation (restact#407)"
  code "[$m] alice deploys aih:decl" 201 "${A[@]}" "${JS[@]}" --data-binary 'function invoke(i){ return "decl"; }' "$B/act/modules?verb=aih:decl&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$m] alice declares sec/pub" 204 "${A[@]}" -X PUT -H "$JA" -d "$PROPS" "$B/act/aih:decl/props"
  code "[$m] alice stores holder aih" 201 "${A[@]}" -X PUT -H "$JA" -d '{"sec":"S3CRET","pub":"OPEN","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/aih"
  code "[$m] alice deploys aih/{id}:rd" 201 "${A[@]}" "${JS[@]}" --data-binary 'function invoke(i){ var s=obj.get("sec"); obj.set("touched","1"); return String(s); }' "$B/act/modules?verb=aih/{id}:rd&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$m] alice declares probe members" 204 "${A[@]}" -X PUT -H "$JA" -d "$PROPS" "$B/act/aih/{id}:rd/props"
  code "[$m] alice deploys aihx:go" 201 "${A[@]}" "${JS[@]}" --data-binary 'function invoke(i){ obj.setAt("aih/9","x","1"); return String(obj.getAt("aih/9","sec")); }' "$B/act/modules?verb=aihx:go&kind=action&exec=public&lang=text/javascript&$WALL"
  nbody "[$m] bob: bound get sec on pending child hides holder value" 'S3CRET' "${BOB[@]}" -X POST "$B/act/aih/7:rd"
  body  "[$m] writing invocation committed (its writer sees touched)" 'touched' "${BOB[@]}" "$B/act/aih/7"
  out="$(curl -gs -w '\n%{http_code}' "${BOB[@]}" -X POST "$B/act/aihx:go")"
  st="${out##*$'\n'}"; out="${out%$'\n'*}"
  if [ "$st" = 200 ] && [[ "$out" != *S3CRET* ]]; then ok "[$m] bob: foreign get-at on child he creates hides holder value"
  else bad "[$m] bob: foreign get-at on child he creates (HTTP $st): $out"; fi
}

# ---- Group 5 helpers: Policy Inheritance (ADR-0062) + Identity Scrub (restactd#1495) ------------
ANCHOR_SHARED='{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}'
ANCHOR_REVOKED='{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}'
ANCHOR_UNMARKED='{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}'

policy_inheritance_suite() {
  local m="$1" AH BH CH
  AH=(-H "Authorization: Bearer $(mint alice)")
  BH=(-H "Authorization: Bearer $(mint bob)")
  CH=(-H "Authorization: Bearer $(mint carol)")
  say "[$m] prefix-inherited object policy (ADR-0062)"
  body "[$m] feature token object-policy-inheritance present" "object-policy-inheritance" "$B/.well-known/restact"
  code "[$m] alice creates marked anchor piws" 201 -X PUT "${AH[@]}" -H "$JA" -d "$ANCHOR_SHARED" "$B/act/piws"
  code "[$m] handing reading down below a folder rule is 400" 400 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"read":["public"],"inherit":["read"]}}' "$B/act/piws/handed"
  code "[$m] ... and stores nothing" 404 "${AH[@]}" "$B/act/piws/handed"
  code "[$m] alice writes child piws/pages/p1" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"body":"secret"}' "$B/act/piws/pages/p1"
  code "[$m] alice writes deep child piws/pages/p1/blocks/b1" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"text":"deep"}' "$B/act/piws/pages/p1/blocks/b1"
  code "[$m] owner alice reads child" 200 "${AH[@]}" "$B/act/piws/pages/p1"
  code "[$m] editor bob reads child" 200 "${BH[@]}" "$B/act/piws/pages/p1"
  code "[$m] stranger carol 404 on child" 404 "${CH[@]}" "$B/act/piws/pages/p1"
  code "[$m] anonymous 404 on child" 404 "$B/act/piws/pages/p1"
  code "[$m] stranger carol 404 at depth 3" 404 "${CH[@]}" "$B/act/piws/pages/p1/blocks/b1"
  code "[$m] owner alice reads depth 3" 200 "${AH[@]}" "$B/act/piws/pages/p1/blocks/b1"
  body "[$m] source is the anchor path" '"source":"piws"' "${AH[@]}" "$B/act/piws/pages/p1?meta=policy"
  code "[$m] stranger carol cannot first-write under tree (404)" 404 -X PUT "${CH[@]}" -H "$JA" -d '{"body":"sneak"}' "$B/act/piws/pages/p2"
  code "[$m] editor bob first-writes under tree (201)" 201 -X PUT "${BH[@]}" -H "$JA" -d '{"body":"legit"}' "$B/act/piws/pages/p2"
  code "[$m] carol still 404 on bob-authored child" 404 "${CH[@]}" "$B/act/piws/pages/p2"
  code "[$m] editor bob cannot rewrite child \$policy (403)" 403 -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":{"read":["public"]}}' "$B/act/piws/pages/p2"
  code "[$m] anchor owner alice may rewrite child \$policy (204)" 204 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/piws/pages/p2"
  code "[$m] anonymous reads the now-public child" 200 "$B/act/piws/pages/p2"
  code "[$m] alice revokes bob at the root" 204 -X PUT "${AH[@]}" -H "$JA" -d "$ANCHOR_REVOKED" "$B/act/piws"
  code "[$m] bob loses access to governed child p1" 404 "${BH[@]}" "$B/act/piws/pages/p1"
  code "[$m] alice still reads p1" 200 "${AH[@]}" "$B/act/piws/pages/p1"
  code "[$m] alice unmarks the anchor" 204 -X PUT "${AH[@]}" -H "$JA" -d "$ANCHOR_UNMARKED" "$B/act/piws"
  code "[$m] the unmarked anchor's public read stays on itself" 200 "$B/act/piws"
  code "[$m] ... p1 is read by its owner" 200 "${AH[@]}" "$B/act/piws/pages/p1"
  code "[$m] ... not by bob" 404 "${BH[@]}" "$B/act/piws/pages/p1"
  code "[$m] ... nor anonymously" 404 "$B/act/piws/pages/p1"
  code "[$m] alice creates sq-anc/inner" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"body":"mine"}' "$B/act/sq-anc/inner"
  code "[$m] bob PUT sq-anc above it -> 409" 409 -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/sq-anc"
  body "[$m] ... with ancestor-claim code" '"restact_code":"ancestor-claim"' -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/sq-anc"
  code "[$m] refused anchor does not exist" 404 "${BH[@]}" "$B/act/sq-anc"
  code "[$m] alice's object is untouched" 200 "${AH[@]}" "$B/act/sq-anc/inner"
  code "[$m] alice may create the anchor" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/sq-anc"
}

# create_right_suite &lt;label&gt; &lt;level&gt;: a folder says who may create below it apart from who may change (ADR-0232).
TWO_SETS='function invoke(i){ obj.setAt(i,"a","1"); obj.setAt(i,"b","2"); return "ok"; }'
create_right_suite() {
  local m="$1" lvl="$2" t o AH BH CH p
  AH=(-H "Authorization: Bearer $(mint alice)")
  BH=(-H "Authorization: Bearer $(mint bob)")
  CH=(-H "Authorization: Bearer $(mint carol)")
  p="cr-$lvl"
  say "[$m/$lvl] who may create below a folder (ADR-0232)"
  for t in object-create-policy creator-matcher; do
    body "[$m/$lvl] feature token $t present" "\"$t\"" "$B/.well-known/restact"
  done
  o='{"$policy":{"inherit":true,"read":["owner","sub:bob","sub:carol"],"write":["owner","sub:bob"],"delete":["owner"]}}'
  code "[$m/$lvl] alice creates a folder without create" 201 -X PUT "${AH[@]}" -H "$JA" -d "$o" "$B/act/$p-w"
  code "[$m/$lvl] without create, a writer creates" 201 -X PUT "${BH[@]}" -H "$JA" -d '{"k":"v"}' "$B/act/$p-w/x"
  code "[$m/$lvl] without create, another may not" 403 -X PUT "${CH[@]}" -H "$JA" -d '{"k":"v"}' "$B/act/$p-w/y"
  need_js "[$m/$lvl] set-at by a caller on create alone" || return 0
  o='{"$policy":{"inherit":true,"read":["owner","sub:bob"],"create":["sub:bob"],"write":["owner"],"delete":["owner"]}}'
  code "[$m/$lvl] alice creates a folder with create" 201 -X PUT "${AH[@]}" -H "$JA" -d "$o" "$B/act/$p"
  code "[$m/$lvl] deploy $p-v:two" 201 "${AH[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$TWO_SETS" "$B/act/modules?verb=$p-v:two&kind=action&exec=public&lang=text/javascript&$WALL"
  if [ "$lvl" = conditional ]; then
    code "[$m/$lvl] the second set-at is a change, which create does not give" 403 -X POST "${BH[@]}" --data "$p/post" "$B/act/$p-v:two"
    body "[$m/$lvl] the first set-at created the object" '"a":"1"' "${AH[@]}" "$B/act/$p/post"
    nbody "[$m/$lvl] the second stored nothing" '"b"' "${AH[@]}" "$B/act/$p/post"
  else
    code "[$m/$lvl] both set-at are the one creation" 200 -X POST "${BH[@]}" --data "$p/post" "$B/act/$p-v:two"
    body "[$m/$lvl] the first is stored" '"a":"1"' "${AH[@]}" "$B/act/$p/post"
    body "[$m/$lvl] the second is stored" '"b":"2"' "${AH[@]}" "$B/act/$p/post"
  fi
}

# A nested marked anchor with another owner: its `$policy` is managed by the anchor above it alone (ADR-0200).
nested_anchor_suite() {
  local m="$1" AH BH CH
  AH=(-H "Authorization: Bearer $(mint alice)")
  BH=(-H "Authorization: Bearer $(mint bob)")
  CH=(-H "Authorization: Bearer $(mint carol)")
  local ANC_OPEN='{"$policy":{"inherit":true,"read":["owner","sub:alice","sub:bob"],"write":["owner","sub:alice","sub:bob"],"delete":["owner"]}}'
  local ANC_ALICE='{"$policy":{"inherit":true,"read":["owner","sub:alice","sub:bob"],"write":["sub:alice"],"delete":["owner"]}}'
  say "[$m] nested marked anchor with another owner"
  code "[$m] alice creates outer anchor pinest" 201 -X PUT "${AH[@]}" -H "$JA" -d "$ANC_OPEN" "$B/act/pinest"
  code "[$m] bob creates pinest/agent" 201 -X PUT "${BH[@]}" -H "$JA" -d '{"k":"v"}' "$B/act/pinest/agent"
  code "[$m] alice marks pinest/agent" 204 -X PUT "${AH[@]}" -H "$JA" -d "$ANC_OPEN" "$B/act/pinest/agent"
  body "[$m] outer owner reads the nested anchor's policy back" '"source":"self"' "${AH[@]}" "$B/act/pinest/agent?meta=policy"
  body "[$m] outer owner reads it back raw" '"inherit":true' "${AH[@]}" "$B/act/pinest/agent?meta=policy&raw=1"
  code "[$m] nested owner bob reads no policy back" 404 "${BH[@]}" "$B/act/pinest/agent?meta=policy"
  code "[$m] stranger carol reads no policy back" 404 "${CH[@]}" "$B/act/pinest/agent?meta=policy"
  code "[$m] anonymous reads no policy back" 404 "$B/act/pinest/agent?meta=policy"
  code "[$m] nested owner bob may not rewrite its policy" 403 -X PUT "${BH[@]}" -H "$JA" -d "$ANC_OPEN" "$B/act/pinest/agent"
  code "[$m] nested owner bob may not clear its policy" 403 -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":null}' "$B/act/pinest/agent"
  code "[$m] outer owner alice rewrites the nested anchor's policy" 204 -X PUT "${AH[@]}" -H "$JA" -d "$ANC_ALICE" "$B/act/pinest/agent"
  code "[$m] bob is refused the rewritten policy's write" 403 -X PUT "${BH[@]}" -H "$JA" -d '{"k":"again"}' "$B/act/pinest/agent"
  code "[$m] outer owner alice restores bob's write" 204 -X PUT "${AH[@]}" -H "$JA" -d "$ANC_OPEN" "$B/act/pinest/agent"
  # Three levels: pinest (alice) / agent (bob) / c1 (alice, marked by the agent): the agent manages c1.
  code "[$m] alice creates pinest/agent/c1" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"k":"v"}' "$B/act/pinest/agent/c1"
  code "[$m] the agent marks c1" 204 -X PUT "${BH[@]}" -H "$JA" -d "$ANC_OPEN" "$B/act/pinest/agent/c1"
  body "[$m] the agent reads c1's policy back" '"source":"self"' "${BH[@]}" "$B/act/pinest/agent/c1?meta=policy"
  code "[$m] the agent rewrites c1's policy" 204 -X PUT "${BH[@]}" -H "$JA" -d "$ANC_OPEN" "$B/act/pinest/agent/c1"
  code "[$m] c1's own owner alice does not manage it" 403 -X PUT "${AH[@]}" -H "$JA" -d "$ANC_OPEN" "$B/act/pinest/agent/c1"
  code "[$m] outer owner alice clears the nested anchor's policy" 204 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":null}' "$B/act/pinest/agent"
}

# A `$policy` on somebody else's object names all three lists (ADR-0031).
JS_FP_DROP='function invoke(i){ obj.setAt("fpd/1","k","v"); return "made"; }'

foreign_policy_suite() {
  local m="$1" AH BH st tag0 all none
  AH=(-H "Authorization: Bearer $(mint alice)")
  BH=(-H "Authorization: Bearer $(mint bob)")
  all='{"read":["sub:alice"],"write":["sub:alice"],"delete":["sub:alice"]}'
  none='{"read":["sub:alice"]}'
  say "[$m] a rule on somebody else's object names all three lists"
  # fp_refused WHAT OBJECT RULE LIST...: alice's RULE is refused, naming each LIST, no list it holds, and not bob.
  fp_refused() {
    local d="$1" obj="$2" rule="$3" got det list; shift 3
    got="$(curl -gs -w '\n%{http_code}' -X PUT "${AH[@]}" -H "$JA" -d "{\"note\":\"n\",\"\$policy\":$rule}" "$B/act/$obj")"
    st="${got##*$'\n'}"; got="${got%$'\n'*}"
    [ "$st" = 400 ] && ok "[$m] $d -> 400" || bad "[$m] $d wanted 400, got $st: $got"
    want_sub "[$m] $d: invalid-input" '"restact_code":"invalid-input"' "$got"
    det="$(jf detail <<<"$got" 2>/dev/null)"
    for list in "$@" owner; do want_sub "[$m] $d: the detail names $list" "'$list'" "$det"; done
    for list in read write delete; do
      case " $* " in *" $list "*) continue;; esac
      case "$det" in *"'$list'"*) bad "[$m] $d: the detail names $list, which was sent: $det";; *) ok "[$m] $d: $list is not named";; esac
    done
    case "$det" in *bob*) bad "[$m] $d: the detail names the object's owner: $det";; *) ok "[$m] $d: the owner is not named";; esac
  }
  code "[$m] alice creates the folder fpf" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}' "$B/act/fpf"
  code "[$m] bob creates fpf/7" 201 -X PUT "${BH[@]}" -H "$JA" -d '{"k":"v"}' "$B/act/fpf/7"
  tag0="$(etag_of "${AH[@]}" "$B/act/fpf/7")"
  fp_refused "without write" fpf/7 '{"read":["sub:alice"],"delete":["sub:alice"]}' write
  fp_refused "without delete" fpf/7 '{"read":["sub:alice"],"write":["sub:alice"]}' delete
  fp_refused "read alone" fpf/7 "$none" write delete
  exact "[$m] no rule was stored" '{}' "${AH[@]}" "$B/act/fpf/7?meta=policy&raw=1"
  nbody "[$m] no property was stored" '"note"' "${AH[@]}" "$B/act/fpf/7"
  same_val "[$m] the ETag is unchanged" "$tag0" "$(etag_of "${AH[@]}" "$B/act/fpf/7")"
  code "[$m] all three named -> 204" 204 -X PUT "${AH[@]}" -H "$JA" -d "{\"\$policy\":$all}" "$B/act/fpf/7"
  code "[$m] bob creates fpf/8" 201 -X PUT "${BH[@]}" -H "$JA" -d '{"k":"v"}' "$B/act/fpf/8"
  code "[$m] owner in write is accepted" 204 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"read":["sub:alice"],"write":["owner"],"delete":["sub:alice"]}}' "$B/act/fpf/8"
  code "[$m] ... and admits bob" 204 -X PUT "${BH[@]}" -H "$JA" -d '{"k":"bob"}' "$B/act/fpf/8"

  code "[$m] alice creates her own item with read alone" 201 -X PUT "${AH[@]}" -H "$JA" -d "{\"\$policy\":$none}" "$B/act/fpf/own"
  code "[$m] ... and rewrites it with read alone" 204 -X PUT "${AH[@]}" -H "$JA" -d "{\"\$policy\":$none}" "$B/act/fpf/own"
  code "[$m] an object outside every folder takes read alone" 201 -X PUT "${AH[@]}" -H "$JA" -d "{\"\$policy\":$none}" "$B/act/fpsolo"

  need_js "[$m] an object of anonymous" || return 0
  code "[$m] alice creates the public folder fpd" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["public"],"write":["public"],"delete":["owner"]}}' "$B/act/fpd"
  code "[$m] deploy fpmk:drop" 201 "${AH[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$JS_FP_DROP" "$B/act/modules?verb=fpmk:drop&kind=action&lang=text/javascript&exec=public&$WALL"
  code "[$m] a caller who is not signed in creates fpd/1" 200 -X POST --data go "$B/act/fpmk:drop"
  body "[$m] its owner is anonymous" '"owner":"anonymous"' "${AH[@]}" "$B/act/fpd/1?meta=policy"
  fp_refused "an object of anonymous, read alone" fpd/1 "$none" write delete
  exact "[$m] no rule was stored on fpd/1" '{}' "${AH[@]}" "$B/act/fpd/1?meta=policy&raw=1"
  code "[$m] ... all three named -> 204" 204 -X PUT "${AH[@]}" -H "$JA" -d "{\"\$policy\":$all}" "$B/act/fpd/1"
}

# A verb writes below an anchor and stays running until the gate opens (restactd#2262).
# The loop is bounded so a gate that never opens ends the call.
JS_HELD='function invoke(i){ obj.setAt("stw/a/kid","k","v");
  for (var n=0; n<5000000; n++) { if (obj.getAt("stwgate","open") === "yes") return "released"; }
  return "gate-never-opened"; }'

# The delete walk must see an object that a live worker created, not only what the parent has indexed.
live_create_delete_suite() {
  local m="$1" AH pid out st n del
  AH=(-H "Authorization: Bearer $(mint alice)")
  need_js "[$m] delete sees a live verb's creation" || return 0
  say "[$m] an anchor's delete sees an object a still-running verb created (restactd#2262)"
  code "[$m] alice creates marked anchor stw" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/stw"
  code "[$m] alice creates the gate" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"open":"no"}' "$B/act/stwgate"
  code "[$m] deploy stwrun:held" 201 "${AH[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$JS_HELD" "$B/act/modules?verb=stwrun:held&kind=action&lang=text/javascript&fuel=50000000000&$WALL"
  code "[$m] a listing under the anchor before the creation" 200 "${AH[@]}" "$B/act?prefix=stw/"
  out="$RUN_DIR/cas-held.$$"
  curl -gs -w '\n%{http_code}' "${AH[@]}" -X POST --data go "$B/act/stwrun:held" >"$out" & pid=$!
  st=
  for n in $(seq 1 200); do
    st="$(curl -gs -o /dev/null -w '%{http_code}' "${AH[@]}" "$B/act/stw/a/kid")"
    [ "$st" = 200 ] && break
    sleep 0.05
  done
  [ "$st" = 200 ] && kill -0 "$pid" 2>/dev/null \
    && ok "[$m] the verb's object is stored and the verb is still running" \
    || bad "[$m] the verb was not held after its write (child HTTP $st, response: $(cat "$out"))"
  del="$(curl -gs -w '\n%{http_code}' -X DELETE "${AH[@]}" "$B/act/stw")"
  case "$del" in *'"restact_code":"governing-anchor"'*$'\n'409) ok "[$m] DELETE of the anchor → 409 governing-anchor";; *) bad "[$m] DELETE of the anchor wanted 409 governing-anchor, got '$del'";; esac
  code "[$m] anonymous cannot read the verb's object" 404 "$B/act/stw/a/kid"
  # The anchor may be gone on a host with the defect; the gate is outside it, so the verb still ends.
  code "[$m] alice opens the gate" 204 -X PUT "${AH[@]}" -H "$JA" -d '{"open":"yes"}' "$B/act/stwgate"
  wait "$pid"
  case "$(cat "$out")" in *released*$'\n'200) ok "[$m] the held verb finished";; *) bad "[$m] the held verb did not finish cleanly: $(cat "$out")";; esac
  rm -f "$out"
}

JS_HEAD='function R(f){ try { f(); return {code:"none",msg:""}; } catch(e) { var m=String(e&&e.message), p=m.split("\u0001");
  return {code: p[2]||"untagged", msg: p.length>3 ? p.slice(3).join(" ") : m}; } }'
JS_SCRUB_PROBE="$JS_HEAD"'
function invoke(i){ return JSON.stringify({
  setat:  R(function(){ obj.setAt("fw/1","k","v"); }),
  getat:  R(function(){ obj.getAt("hid/1","k"); }),
  declo:  R(function(){ obj.setAt("fp/1","pk","v"); }),
  policy: R(function(){ obj.setAt("pw/1","$policy",JSON.stringify({read:["public"]})); }),
  gov:    R(function(){ obj.setAt("gv/new","k","v"); }),
  rmat:   R(function(){ obj.removeAt("fw/1","k"); }),
  cas:    R(function(){ obj.setAtIf("fw/1","k","v",null); }),
  query:  R(function(){ var q=obj.query({prefix:"hid/",limit:5}); if (q.objects.length) throw new Error("listed"); }),
  comp:   R(function(){ compose("ex/1:locked",""); }),
  relay:  R(function(){ compose("cal:inner",""); }),
  owner:  R(function(){ compose("ro/1:outer",""); }),
  rsv1:   R(function(){ obj.setAt("tokens/grants/x","k","v"); }),
  rsv2:   R(function(){ obj.setAt("tokens/exchange/y","k","v"); }),
  rsvat:  R(function(){ obj.setAtIf("tokens/grants/x","k","v",null); })
}); }'
JS_SCRUB_BOUND="$JS_HEAD"'
function invoke(i){ return JSON.stringify({
  set:    R(function(){ obj.set("k","v"); }),
  remove: R(function(){ obj.remove("k"); }),
  cas:    R(function(){ obj.setAtIf("fw/1","k","v",null); })
}); }'
# A declared-`acl` refusal ends the call though the verb catches it, so each has a verb of its own.
JS_PROP='function invoke(i){ try { obj.setAt("dd/1","doc","x"); } catch(e){} return "caught"; }'
JS_BDD='function invoke(i){ try { obj.set("doc","x"); } catch(e){} return "caught"; }'
PY_PROP='def invoke(i):
    try:
        obj.set_at("dd/1", "doc", "x")
    except Exception:
        pass
    return "caught"'
JS_BFP="$JS_HEAD"'
function invoke(i){ return JSON.stringify({ set: R(function(){ obj.set("pk","v"); }) }); }'
JS_INNER='function invoke(i){ obj.setAt("fw/1","k","v"); return "wrote"; }'
JS_RO='function invoke(i){ return compose("ex2/1:other",""); }'
JS_NOP='function invoke(i){ return "ok"; }'
JS_RV='function invoke(i){ return compose("tokens/grants/x:probe",""); }'
PY_SCRUB_PROBE='import json
def R(f):
    try:
        f()
        return {"code": "none", "msg": ""}
    except Exception as e:
        return {"code": "err", "msg": str(e)}
def invoke(i):
    return json.dumps({
        "setat": R(lambda: obj.set_at("fw/1", "k", "v")),
        "getat": R(lambda: obj.get_at("hid/1", "k")),
        "rmat":  R(lambda: obj.remove_at("fw/1", "k")),
        "cas":   R(lambda: obj.set_at_if("fw/1", "k", "v", None)),
        "comp":  R(lambda: compose("ex/1:locked", "")),
    })'

scrub_deploy() {
  code "deploy $2" 201 -H "Authorization: Bearer $1" -X POST -H "Content-Type: $4" --data-binary "$5" \
    "$B/act/modules?verb=$2&kind=$3&lang=$4&$WALL${6:-}"
}
scrub_expect() {
  local got; got="$(printf '%s' "$2" | jq -r "$3.code" 2>/dev/null)"
  [ "$got" = "$4" ] && ok "$1 provoked ($4)" || bad "$1 not provoked: wanted code '$4', got '$got'"
}
scrub_clean() {
  local who
  for who in "$MARK" "$OWN" "$OTH"; do
    case "$2" in *"$who"*) bad "$1 leaks '$who': $2"; return;; esac
  done
  ok "$1 names no principal"
}

identity_scrub_suite() { # identity_scrub_suite <label> <extra-restart-flags...>
  local p="$1"; shift
  if ! command -v jq >/dev/null 2>&1 || [ "$HAVE_JS" = 0 ] || [ "$HAVE_PY" = 0 ]; then
    skip "[$p] identity-scrub needs jq + JS + Python runners"
    return 0
  fi
  local O M J=(-H "$JA") R OT MT G GID X DT actor_tok
  OT="$(mint "$OWN")"; MT="$(mint "$MARK")"
  O=(-H "Authorization: Bearer $OT"); M=(-H "Authorization: Bearer $MT")

  say "[$p] refusal-detail identity scrub (restactd#1495)"
  code "[$p] fw/1" 201 "${O[@]}" -X PUT "${J[@]}" --data '{"k":"orig","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/fw/1"
  code "[$p] hid/1" 201 "${O[@]}" -X PUT "${J[@]}" --data '{"k":"x","$policy":{"read":["owner"],"write":["owner"]}}' "$B/act/hid/1"
  code "[$p] pw/1" 201 "${O[@]}" -X PUT "${J[@]}" --data '{"k":"x","$policy":{"read":["public"],"write":["public"]}}' "$B/act/pw/1"
  code "[$p] gv anchor" 201 "${O[@]}" -X PUT "${J[@]}" --data '{"$policy":{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/gv"
  scrub_deploy "$OT" "dd:decl" action text/javascript "$JS_NOP" '&exec=public'
  code "[$p] declare dd props" 204 "${O[@]}" -X PUT "${J[@]}" --data '{"dataProperties":[{"name":"editor","acl":{"read":["public"],"write":["public"]}},{"name":"doc","acl":{"read":["public"],"write":["prop:editor"]}}]}' "$B/act/dd:decl/props"
  code "[$p] dd/1" 201 "${O[@]}" -X PUT "${J[@]}" --data "{\"editor\":\"$OWN\",\"\$policy\":{\"read\":[\"public\"],\"write\":[\"public\"]}}" "$B/act/dd/1"
  code "[$p] fp/1" 201 "${O[@]}" -X PUT "${J[@]}" --data '{"pk":"orig","$policy":{"read":["public"],"write":["owner"]}}' "$B/act/fp/1"
  scrub_deploy "$OT" "fp:decl" action text/javascript "$JS_NOP" '&exec=public'
  code "[$p] declare fp props" 204 "${O[@]}" -X PUT "${J[@]}" --data '{"dataProperties":[{"name":"pk","acl":{"read":["public"],"write":["public"]}}]}' "$B/act/fp:decl/props"
  scrub_deploy "$OT" "dd/{id}:bound" action text/javascript "$JS_BDD" '&exec=public'
  scrub_deploy "$OT" "fp/{id}:bound" action text/javascript "$JS_BFP" '&exec=public'
  scrub_deploy "$OT" "ex/{id}:locked" function text/javascript "$JS_NOP"
  scrub_deploy "$(mint "$OTH")" "ex2/{id}:other" function text/javascript "$JS_NOP"
  scrub_deploy "$OT" "cal:inner" action text/javascript "$JS_INNER" '&exec=public'
  scrub_deploy "$OT" "ro/{id}:outer" function text/javascript "$JS_RO" '&exec=public&runs_as=owner&calls=ex2/1:other'
  scrub_deploy "$OT" "pr/{id}:run" action text/javascript "$JS_SCRUB_PROBE" '&exec=public&calls=ex/1:locked,cal:inner,ro/1:outer'
  scrub_deploy "$OT" "fw/{id}:bound" action text/javascript "$JS_SCRUB_BOUND" '&exec=public'
  scrub_deploy "$OT" "tokens/grants/x:probe" action text/javascript "$JS_SCRUB_BOUND" '&exec=public'
  scrub_deploy "$OT" "rv:run" action text/javascript "$JS_RV" '&exec=public&calls=tokens/grants/x:probe'
  scrub_deploy "$OT" "pp/{id}:run" action text/x-python "$PY_SCRUB_PROBE" '&exec=public&calls=ex/1:locked'
  scrub_deploy "$OT" "pr/{id}:prop" action text/javascript "$JS_PROP" '&exec=public'
  scrub_deploy "$OT" "pp/{id}:prop" action text/x-python "$PY_PROP" '&exec=public'

  local body status
  hit() {
    local d="$1" want="$2"; shift 2
    body="$(curl -gs -w '\n%{http_code}' "$@")"; status="${body##*$'\n'}"; body="${body%$'\n'*}"
    [ "$status" = "$want" ] && ok "[$p] $d provoked (HTTP $status)" || bad "[$p] $d wanted $want, got $status: $body"
    scrub_clean "[$p] $d body" "$body"
  }

  R="$(curl -gs "${M[@]}" -X POST "$B/act/pr/1:run")"
  printf '%s\n' "$R" | jq . >/dev/null 2>&1 || { bad "[$p] probe did not return JSON: $R"; return; }
  scrub_expect "[$p] foreign set-at" "$R" .setat forbidden
  scrub_expect "[$p] get-at without read" "$R" .getat none
  code "[$p] control: hid/1 unreadable" 404 "${M[@]}" "$B/act/hid/1"
  scrub_expect "[$p] declared property under object grant" "$R" .declo forbidden
  scrub_expect "[$p] \$policy write" "$R" .policy forbidden
  scrub_expect "[$p] governed prefix" "$R" .gov forbidden
  scrub_expect "[$p] remove-at" "$R" .rmat forbidden
  scrub_expect "[$p] set-at-if" "$R" .cas forbidden
  scrub_expect "[$p] compose execute" "$R" .comp forbidden
  scrub_expect "[$p] relayed callee refusal" "$R" .relay forbidden
  scrub_expect "[$p] runs-as-owner execute" "$R" .owner forbidden
  scrub_expect "[$p] query empty" "$R" .query none
  scrub_clean "[$p] JS probe response" "$R"
  scrub_expect "[$p] set-at reserved delegation path" "$R" .rsv1 forbidden
  scrub_expect "[$p] set-at reserved exchange path" "$R" .rsv2 forbidden
  scrub_expect "[$p] set-at-if reserved delegation path" "$R" .rsvat forbidden
  local k
  for k in setat getat declo policy gov rmat cas comp relay owner rsv1 rsv2 rsvat; do
    scrub_clean "[$p] JS $k message" "$(printf '%s' "$R" | jq -r ".$k.msg")"
  done
  case "$(printf '%s' "$R" | jq -r .owner.msg)" in *"$OWN"*) bad "[$p] runs-as-owner names '$OWN'";; *) ok "[$p] runs-as-owner names no principal";; esac

  R="$(curl -gs "${M[@]}" -X POST "$B/act/fw/1:bound")"
  scrub_expect "[$p] bound set" "$R" .set forbidden
  scrub_expect "[$p] bound remove" "$R" .remove forbidden
  scrub_expect "[$p] bound set-at-if" "$R" .cas forbidden
  scrub_clean "[$p] bound probe response" "$R"

  hit "property ACL" 403 "${M[@]}" -X POST "$B/act/pr/1:prop"
  hit "bound set prop ACL" 403 "${M[@]}" -X POST "$B/act/dd/1:bound"
  R="$(curl -gs "${M[@]}" -X POST "$B/act/fp/1:bound")"
  scrub_expect "[$p] bound set object grant" "$R" .set forbidden
  scrub_clean "[$p] bound object-grant probe response" "$R"

  R="$(curl -gs "${M[@]}" -X POST "$B/act/rv:run")"
  printf '%s\n' "$R" | jq . >/dev/null 2>&1 || { bad "[$p] reserved-path probe not JSON: $R"; return; }
  scrub_expect "[$p] bound set at reserved path" "$R" .set forbidden
  scrub_clean "[$p] reserved-path probe response" "$R"
  case "$(printf '%s' "$R" | jq -r .set.msg)" in *reserved*) ok "[$p] bound-set refusal is reserved-path";; *) bad "[$p] bound-set refusal: $(printf '%s' "$R" | jq -c .set)";; esac

  # Delegated frame
  actor_tok="$(mint "$ACT")"
  G="$(curl -gs -X POST -H "Authorization: Bearer $MT" "${J[@]}" --data "{\"actor\":\"$ACT\"}" "$B/act/tokens/grants")"
  GID="$(printf '%s' "$G" | jq -r .id 2>/dev/null)"
  [ -n "$GID" ] && [ "$GID" != null ] && ok "[$p] grant created" || { bad "[$p] no grant: $G"; return; }
  code "[$p] widen grant" 200 -X PATCH -H "Authorization: Bearer $MT" "${J[@]}" --data '{"read_only":false}' "$B/act/tokens/grants/$GID"
  X="$(curl -gs -X POST -H 'Content-Type: application/x-www-form-urlencoded' \
    --data-urlencode 'grant_type=urn:ietf:params:oauth:grant-type:token-exchange' \
    --data-urlencode "subject_token=$GID" --data-urlencode 'subject_token_type=urn:restact:params:oauth:token-type:grant' \
    --data-urlencode "actor_token=$actor_tok" --data-urlencode 'actor_token_type=urn:ietf:params:oauth:token-type:access_token' \
    "$B/act/tokens/exchange")"
  DT="$(printf '%s' "$X" | jq -r .access_token 2>/dev/null)"
  [ -n "$DT" ] && [ "$DT" != null ] && ok "[$p] delegated token minted" || { bad "[$p] no delegated token: $X"; return; }
  R="$(curl -gs -H "Authorization: Bearer $DT" -X POST "$B/act/pr/1:run")"
  printf '%s\n' "$R" | jq . >/dev/null 2>&1 || { bad "[$p] delegated probe not JSON: $R"; return; }
  scrub_expect "[$p] delegated foreign set-at" "$R" .setat forbidden
  scrub_expect "[$p] delegated compose execute" "$R" .comp forbidden
  scrub_expect "[$p] delegated reserved path" "$R" .rsv1 forbidden
  scrub_clean "[$p] delegated probe response" "$R"
  case "$R" in *"$ACT"*) bad "[$p] delegated probe names actor '$ACT': $R";; *) ok "[$p] delegated probe never names actor";; esac
  hit "delegated property ACL" 403 -H "Authorization: Bearer $DT" -X POST "$B/act/pr/1:prop"

  # Python probe
  R="$(curl -gs "${M[@]}" -X POST "$B/act/pp/1:run")"
  printf '%s\n' "$R" | jq . >/dev/null 2>&1 || { bad "[$p] Python probe not JSON: $R"; return; }
  for k in setat rmat cas comp; do
    case "$(printf '%s' "$R" | jq -r ".$k.msg")" in *forbidden*) ok "[$p] Python $k provoked (forbidden)";; *) bad "[$p] Python $k not provoked: $(printf '%s' "$R" | jq -c ".$k")";; esac
  done
  scrub_expect "[$p] Python get-at absent" "$R" .getat none
  scrub_clean "[$p] Python probe response" "$R"
  hit "Python property ACL" 403 "${M[@]}" -X POST "$B/act/pp/1:prop"

  # Owner control
  R="$(curl -gs "${O[@]}" -X POST "$B/act/pr/1:run")"
  scrub_expect "[$p] owner set-at admitted" "$R" .setat none

  # Direct data-plane, management & registration-cap refusals
  hit "PUT fw/1" 403 "${M[@]}" -X PUT "${J[@]}" --data '{"k":"x"}' "$B/act/fw/1"
  hit "PUT blob fw/1" 403 "${M[@]}" -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'x' "$B/act/fw/1"
  hit "DELETE fw/1" 403 "${M[@]}" -X DELETE "$B/act/fw/1"
  hit "PUT fw/1 with \$owner" 403 "${M[@]}" -X PUT "${J[@]}" --data '{"$owner":"x"}' "$B/act/fw/1"
  hit "PUT gv/new (governed)" 403 "${M[@]}" -X PUT "${J[@]}" --data '{"k":"x"}' "$B/act/gv/new"
  hit "PUT fw/1 empty" 403 "${M[@]}" -X PUT "${J[@]}" --data '{}' "$B/act/fw/1"
  hit "PUT fp/1 pk" 403 "${M[@]}" -X PUT "${J[@]}" --data '{"pk":"x"}' "$B/act/fp/1"
  hit "PUT dd/1 doc" 403 "${M[@]}" -X PUT "${J[@]}" --data '{"doc":"x"}' "$B/act/dd/1"
  hit "GET ex/1:locked" 403 "${M[@]}" "$B/act/ex/1:locked"
  hit "POST modules over cal:inner" 403 "${M[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$JS_NOP" "$B/act/modules?verb=cal:inner&kind=action&lang=text/javascript&$WALL"
  hit "PUT cal:inner/policy" 403 "${M[@]}" -X PUT "${J[@]}" --data '{"execute":["public"]}' "$B/act/cal:inner/policy"
  hit "POST tokens/sub unreadable" 403 "${M[@]}" -X POST "${J[@]}" --data '{"prefix":"hid/1"}' "$B/act/tokens/sub"
  code "[$p] first schedule admitted" 201 "${M[@]}" -X POST "${J[@]}" --data '{"target":"cal:inner","intervalSeconds":3600}' "$B/act/schedules"
  hit "POST schedules past cap" 429 "${M[@]}" -X POST "${J[@]}" --data '{"target":"cal:inner","intervalSeconds":3600}' "$B/act/schedules"
  code "[$p] first subscription admitted" 201 "${M[@]}" -X POST "${J[@]}" --data '{"topic":"fw/1","target":"cal:inner"}' "$B/act/subscriptions"
  hit "POST subscriptions past cap" 429 "${M[@]}" -X POST "${J[@]}" --data '{"topic":"fw/1","target":"cal:inner"}' "$B/act/subscriptions"

  # Legacy ownerless object under governed anchor
  scrub_deploy "$OT" "gv/{id}:bound" action text/javascript "$JS_SCRUB_BOUND" '&exec=public'
  code "[$p] seed gv/legacy" 201 "${O[@]}" -X PUT "${J[@]}" --data '{"k":"x"}' "$B/act/gv/legacy"
  stop_host
  python3 -I - "$DATA/store/state" gv/legacy <<'PY' || { bad "[$p] could not rewrite gv/legacy"; return 1; }
import hashlib, json, sys
state, path = sys.argv[1:3]
f = "%s/%s.json" % (state, hashlib.sha256(path.encode()).hexdigest())
d = json.load(open(f))
assert "$owner" in d, f
del d["$owner"]
json.dump(d, open(f, "w"))
PY
  launch_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 "$@" || return 1
  R="$(curl -gs "${M[@]}" -X POST "$B/act/gv/legacy:bound")"
  printf '%s\n' "$R" | jq . >/dev/null 2>&1 || { bad "[$p] legacy probe not JSON: $R"; return; }
  scrub_expect "[$p] bound set on ownerless object" "$R" .set forbidden
  scrub_clean "[$p] legacy probe response" "$R"
}

# A private parent and another principal's object below it, created at once. One at a time the second of
# the two is refused, so no round may leave both (restactd#2329). Judged from the stored objects.
create_race_suite() {
  local m="$1" out line k v rounds=100
  say "[$m] a private parent and a child below it, created at once (restactd#2329)"
  out="$(B="$B" T_ALICE="$(mint alice)" T_BOB="$(mint bob)" python3 -I - "$rounds" <<'PY'
import json, os, random, sys, threading, time, urllib.error, urllib.request
base, alice, bob = "http://" + os.environ["B"], os.environ["T_ALICE"], os.environ["T_BOB"]
def rq(tok, method, path, body=None):
    req = urllib.request.Request(base + "/act/" + path, method=method,
        data=None if body is None else json.dumps(body).encode(), headers={"Authorization": "Bearer " + tok})
    if body is not None:
        req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()
private = {"p": "1", "$policy": {"inherit": True, "read": ["owner"], "write": ["owner"], "delete": ["owner"]}}
def owner(tok, path):
    st, b = rq(tok, "GET", path + "?meta=policy")
    return json.loads(b).get("owner") if st == 200 else None
done = stray = lost = odd = 0
for i in range(int(sys.argv[1])):
    box = "crace%d/box" % i
    res = {}
    def go(name, tok, path, body):
        time.sleep(random.random() * 0.003)
        res[name] = rq(tok, "PUT", path, body)[0]
    ts = [threading.Thread(target=go, args=("box", alice, box, private))]
    ts += [threading.Thread(target=go, args=("x%d" % j, bob, box + "/x%d" % j, {"x": "1"})) for j in range(4)]
    for t in ts: t.start()
    for t in ts: t.join()
    if len(res) != 5 or any(s not in (201, 404, 409) for s in res.values()):
        odd += 1
        continue
    done += 1
    has_box = owner(alice, box) == "alice"
    # Alice sees a row below her own object; bob sees it when she has none.
    rows = sum("bob" in (owner(alice, box + "/x%d" % j), owner(bob, box + "/x%d" % j)) for j in range(4))
    if has_box and rows:
        stray += 1
    # A 201 is stored, and a round stores the parent or at least one child.
    if (res["box"] == 201) != has_box or sum(res["x%d" % j] == 201 for j in range(4)) != rows or not (has_box or rows):
        lost += 1
print("done=%d stray=%d lost=%d odd=%d" % (done, stray, lost, odd))
PY
)"
  line="${out##*$'\n'}"
  for k in "done=$rounds" "stray=0" "lost=0" "odd=0"; do
    v=" $line "
    case "$v" in *" $k "*) ok "[$m] creation race: $k";; *) bad "[$m] creation race: wanted $k, got '$line'";; esac
  done
}

# ---- Group 6 helpers: Governed Creation (ADR-0085) + Verb Write on Unreadable Object ------------
governed_creation_suite() {
  local m="$1" AH BH CH
  AH=(-H "Authorization: Bearer $(mint alice)")
  BH=(-H "Authorization: Bearer $(mint bob)")
  CH=(-H "Authorization: Bearer $(mint carol)")
  say "[$m] governed creation (ADR-0085)"
  body "[$m] feature token governed-creation present" "governed-creation" "$B/.well-known/restact"
  code "[$m] alice PUT zzz/never/seen (no \$policy) -> 403" 403 -X PUT "${AH[@]}" -H "$JA" -d '{"body":"squat"}' "$B/act/zzz/never/seen"
  code "[$m] refused create does not exist" 404 "${AH[@]}" "$B/act/zzz/never/seen"
  code "[$m] alice PUT ws-gc (marked self-anchor) -> 201" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}' "$B/act/ws-gc"
  code "[$m] alice PUT ws-gc/child -> 201" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"body":"under the new anchor"}' "$B/act/ws-gc/child"
  code "[$m] stranger carol 404 on ws-gc/child" 404 "${CH[@]}" "$B/act/ws-gc/child"
  code "[$m] editor bob 200 on ws-gc/child" 200 "${BH[@]}" "$B/act/ws-gc/child"
  code "[$m] alice PUT plain-gc (unmarked self-anchor) -> 201" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/plain-gc"
  code "[$m] anonymous reads plain-gc" 200 "$B/act/plain-gc"
  code "[$m] policy-less child under plain-gc -> 403" 403 -X PUT "${BH[@]}" -H "$JA" -d '{"body":"x"}' "$B/act/plain-gc/child"
  code "[$m] alice PUT ws-gc2 (marked anchor) -> 201" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}' "$B/act/ws-gc2"
  code "[$m] carol cannot first-write under ws-gc2 (404)" 404 -X PUT "${CH[@]}" -H "$JA" -d '{"body":"sneak"}' "$B/act/ws-gc2/p1"
  code "[$m] bob first-writes under ws-gc2 (201)" 201 -X PUT "${BH[@]}" -H "$JA" -d '{"body":"legit"}' "$B/act/ws-gc2/p1"
  code "[$m] carol still 404 on bob-authored child" 404 "${CH[@]}" "$B/act/ws-gc2/p1"
  code "[$m] alice creates sq-gc/inner" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/sq-gc/inner"
  code "[$m] bob PUT sq-gc above it -> 409" 409 -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/sq-gc"
  body "[$m] ... ancestor-claim code" '"restact_code":"ancestor-claim"' -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/sq-gc"
  code "[$m] refused anchor does not exist" 404 "${AH[@]}" "$B/act/sq-gc"
  code "[$m] alice may create anchor above her own object" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/sq-gc"
}

atomic_write_leg() {
  local m="$1" A BOB JSON=(-X PUT -H "$JA") absent unread shared
  local SRC='function invoke(i){ try { obj.setAt(String(i),"x","y"); return "wrote"; } catch(e){ return "refused:"+String((e&&e.message)||e); } }'
  need_js "[$m] verb write to unreadable object" || return 0
  A=(-H "Authorization: Bearer $(mint alice)")
  BOB=(-H "Authorization: Bearer $(mint bob)")
  say "[$m] verb write to unreadable object answered as absent"
  code "[$m] alice marks owner-only anchor ws" 201 "${A[@]}" "${JSON[@]}" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/ws"
  code "[$m] alice stores ws/priv" 201 "${A[@]}" "${JSON[@]}" -d '{"k":"v"}' "$B/act/ws/priv"
  code "[$m] alice stores ws/shared" 201 "${A[@]}" "${JSON[@]}" -d '{"k":"v","$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}}' "$B/act/ws/shared"
  code "[$m] alice deploys vt:w" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$SRC" "$B/act/modules?verb=vt:w&kind=action&exec=public&lang=text/javascript&$WALL"
  body "[$m] owner writes ws/priv" "wrote" "${A[@]}" -X POST --data-binary 'ws/priv' "$B/act/vt:w"
  absent="$(curl -gs "${BOB[@]}" -X POST --data-binary 'ws/ghost' "$B/act/vt:w")"
  unread="$(curl -gs "${BOB[@]}" -X POST --data-binary 'ws/priv' "$B/act/vt:w")"
  shared="$(curl -gs "${BOB[@]}" -X POST --data-binary 'ws/shared' "$B/act/vt:w")"
  case "$absent" in *refused:*not-found*) ok "[$m] absent target refused not-found";; *) bad "[$m] absent target: $absent";; esac
  [ "$unread" = "$absent" ] && ok "[$m] unreadable target answered as absent" || bad "[$m] unreadable '$unread' vs absent '$absent'"
  case "$unread" in *sub-verb*|*deployed*) bad "[$m] object write not-found names sub-verbs: $unread";; *) ok "[$m] no sub-verb wording";; esac
  case "$shared" in *forbidden*) ok "[$m] reader without write is forbidden";; *) bad "[$m] readable target: $shared";; esac
}

# =================================================================================================
# RUN ALL GROUPS
# Each group owns its hosts and its tokens: a host that fails to boot fails that group (and its own legs) and the
# run goes on to the summary, so one broken configuration never hides the verdicts of the others.
# =================================================================================================

# probe_build: the Wasm probes the object cells deploy. Prebuilt, a missing artifact is exit 2 (the run was set up wrong);
# otherwise a build that fails is a failure, never a silent skip of the cells that need it.
probe_build() {
  local ex path
  for ex in obj-probe obj-remove-probe; do
    path="examples/$ex/target/wasm32-wasip1/release/$(echo "$ex" | tr - _).wasm"
    if guests_prebuilt; then require_guest "$path" || exit 2; ok "$ex prebuilt"
    elif GUEST_BUILD_LOG="$RUN_DIR/restact-$ex-build.log" build_guest component "$ex"; then ok "$ex builds against the typed WIT"
    else bad "$ex does not build (see $RUN_DIR/restact-$ex-build.log)"; fi
  done
}

# ---- Object access facet (restactd#2183): GET <obj>?meta=access, a caller's own {read, write, delete, manage} ---------
# access_bits DESC WANT CURL-ARGS...: the four members, in that order, equal WANT (a JSON array of booleans).
access_bits() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@" | jq -c '[.read,.write,.delete,.manage]' 2>/dev/null)"; [ "$g" = "$w" ] && ok "$d" || bad "$d — wanted $w, got '$g'"; }
# same_as_get DESC PATH [CURL-ARGS...]: the facet's answer to a caller who may not read is the 404 a plain GET gives, byte for byte.
same_as_get() {
  local d="$1" p="$2" g f; shift 2
  g="$(curl -gs -w '\n%{http_code}' "$@" "$B/act/$p")"; f="$(curl -gs -w '\n%{http_code}' "$@" "$B/act/$p?meta=access")"
  case "$g" in *$'\n404') ;; *) bad "$d — control GET is not 404: '$g'"; return;; esac
  [ "$f" = "$g" ] && ok "$d" || bad "$d — facet '$f' vs GET '$g'"
}

access_facet_suite() {
  local m="$1" AH BH CH hd
  AH=(-H "Authorization: Bearer $(mint alice)")
  BH=(-H "Authorization: Bearer $(mint bob)")
  CH=(-H "Authorization: Bearer $(mint carol)")
  say "[$m] caller's own access to an object (?meta=access)"
  body "[$m] discovery advertises object-access-read" '"object-access-read"' "$B/.well-known/restact"
  code "[$m] alice creates acc/own (public read, owner write)" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/acc/own"
  access_bits "[$m] the owner holds all four" '[true,true,true,true]' "${AH[@]}" "$B/act/acc/own?meta=access"
  access_bits "[$m] a reader who is not the owner reads only" '[true,false,false,false]' "${BH[@]}" "$B/act/acc/own?meta=access"
  access_bits "[$m] an anonymous caller under auth reads only" '[true,false,false,false]' "$B/act/acc/own?meta=access"
  code "[$m] the answer is 200" 200 "${BH[@]}" "$B/act/acc/own?meta=access"
  hd="$(curl -gs -o /dev/null -D - "${BH[@]}" "$B/act/acc/own?meta=access" | tr -d '\r' | tr 'A-Z' 'a-z')"
  case "$hd" in *$'\netag:'*) bad "[$m] the facet carries an ETag";; *) ok "[$m] the facet carries no ETag";; esac
  case "$hd" in *$'\ncache-control:'*no-store*) ok "[$m] Cache-Control: no-store";; *) bad "[$m] no Cache-Control: no-store ($hd)";; esac
  case "$hd" in *$'\ncontent-type: application/json'*) ok "[$m] application/json";; *) bad "[$m] not application/json ($hd)";; esac
  code "[$m] alice creates acc/hidden (owner read)" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/acc/hidden"
  same_as_get "[$m] a non-reader's facet is the GET 404" acc/hidden "${BH[@]}"
  same_as_get "[$m] an anonymous non-reader's facet is the GET 404" acc/hidden
  same_as_get "[$m] a missing object's facet is the GET 404" acc/absent "${BH[@]}"
  code "[$m] alice creates acc/dropbox (owner read, public write)" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"k":"v","$policy":{"read":["owner"],"write":["public"],"delete":["owner"]}}' "$B/act/acc/dropbox"
  same_as_get "[$m] a write-only caller's facet is the GET 404" acc/dropbox "${BH[@]}"
  code "[$m] alice creates acc/open (public write)" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"k":"v","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}' "$B/act/acc/open"
  access_bits "[$m] a non-owner on a write-public object writes, never manages" '[true,true,false,false]' "${BH[@]}" "$B/act/acc/open?meta=access"
  code "[$m] control: bob's write to acc/open is admitted" 204 -X PUT "${BH[@]}" -H "$JA" -d '{"k":"bob"}' "$B/act/acc/open"
  code "[$m] control: bob may not write \$policy of acc/open" 403 -X PUT "${BH[@]}" -H "$JA" -d '{"$policy":{"read":["public"]}}' "$B/act/acc/open"

  # An editor named by a governing anchor writes through it, and still neither deletes nor manages.
  code "[$m] alice creates the marked anchor accan" 201 -X PUT "${AH[@]}" -H "$JA" -d "$ANCHOR_SHARED" "$B/act/accan"
  code "[$m] alice writes accan/pages/p1" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"body":"x"}' "$B/act/accan/pages/p1"
  access_bits "[$m] an editor through the anchor" '[true,true,false,false]' "${BH[@]}" "$B/act/accan/pages/p1?meta=access"
  access_bits "[$m] the anchor's owner on the child" '[true,true,true,true]' "${AH[@]}" "$B/act/accan/pages/p1?meta=access"
  same_as_get "[$m] a stranger under the anchor gets the GET 404" accan/pages/p1 "${CH[@]}"

  # A write scope bounds the write side of the answer as it bounds the writes, and the answer echoes it.
  access_bits "[$m] outside the write scope, only read" '[true,false,false,false]' "${AH[@]}" -H 'Restact-Write-Scope: "acc/elsewhere"' "$B/act/acc/own?meta=access"
  hd="$(curl -gs -o /dev/null -D - "${AH[@]}" -H 'Restact-Write-Scope: "acc/elsewhere"' "$B/act/acc/own?meta=access" | tr -d '\r' | tr 'A-Z' 'a-z')"
  case "$hd" in *$'\nrestact-write-scope:'*) ok "[$m] the scoped answer echoes the scope";; *) bad "[$m] the scoped answer does not echo Restact-Write-Scope ($hd)";; esac
  access_bits "[$m] inside the write scope, all four" '[true,true,true,true]' "${AH[@]}" -H 'Restact-Write-Scope: "acc/own"' "$B/act/acc/own?meta=access"
  access_bits "[$m] a scope of none leaves only read" '[true,false,false,false]' "${AH[@]}" -H 'Restact-Write-Scope: none' "$B/act/acc/own?meta=access"
  hd="$(curl -gs -o /dev/null -D - "${AH[@]}" "$B/act/acc/own?meta=access" | tr -d '\r' | tr 'A-Z' 'a-z')"
  case "$hd" in *$'\nrestact-write-scope:'*) bad "[$m] an unscoped answer carries the scope field";; *) ok "[$m] an unscoped answer carries no scope field";; esac
}

# private_object_suite <label>: an object without a `$policy` is its owner's, and a folder can hand reading
# down (ADR-0226). Runs with folder rules off.
private_object_suite() {
  local m="$1" AH BH CH p="po" own='{"read":["owner"],"write":["owner"],"delete":["owner"]}' v n=0
  AH=(-H "Authorization: Bearer $(mint alice)")
  BH=(-H "Authorization: Bearer $(mint bob)")
  CH=(-H "Authorization: Bearer $(mint carol)")
  say "[$m] new objects are private; a folder can hand reading down"
  body "[$m] discovery advertises object-read-inheritance" '"object-read-inheritance"' "$B/.well-known/restact"
  code "[$m] alice creates $p/note without a policy" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"k":"v"}' "$B/act/$p/note"
  code "[$m] the owner reads it" 200 "${AH[@]}" "$B/act/$p/note"
  code "[$m] another signed-in caller gets 404" 404 "${BH[@]}" "$B/act/$p/note"
  code "[$m] an anonymous caller gets 404" 404 "$B/act/$p/note"
  body  "[$m] the owner's listing has it" "$p/note" "${AH[@]}" "$B/act?prefix=$p/"
  nbody "[$m] another caller's listing has no row" "$p/note" "${BH[@]}" "$B/act?prefix=$p/"
  nbody "[$m] an anonymous listing has no row" "$p/note" "$B/act?prefix=$p/"

  code "[$m] alice creates a folder handing reading down to bob" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"],"inherit":["read"]}}' "$B/act/$p/links"
  code "[$m] alice adds a link" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"url":"a"}' "$B/act/$p/links/a"
  code "[$m] bob reads it through the folder" 200 "${BH[@]}" "$B/act/$p/links/a"
  body "[$m] ... and finds it listed" "$p/links/a" "${BH[@]}" "$B/act?prefix=$p/links/"
  code "[$m] carol, not named by the folder, gets 404" 404 "${CH[@]}" "$B/act/$p/links/a"
  code "[$m] an anonymous caller gets 404" 404 "$B/act/$p/links/a"
  code "[$m] reading is all the folder hands down: bob may not write" 403 -X PUT "${BH[@]}" -H "$JA" -d '{"url":"b"}' "$B/act/$p/links/a"
  body "[$m] ?meta=policy names the folder" "\"readFrom\":\"$p/links\"" "${AH[@]}" "$B/act/$p/links/a?meta=policy"
  code "[$m] carol adds her own link" 201 -X PUT "${CH[@]}" -H "$JA" -d '{"url":"c"}' "$B/act/$p/links/c"
  code "[$m] the folder's owner reads carol's link" 200 "${AH[@]}" "$B/act/$p/links/c"
  code "[$m] so does bob" 200 "${BH[@]}" "$B/act/$p/links/c"

  code "[$m] alice creates a nearer closed object" 201 -X PUT "${AH[@]}" -H "$JA" -d "{\"\$policy\":$own}" "$B/act/$p/links/drafts"
  code "[$m] alice adds a draft" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"url":"d"}' "$B/act/$p/links/drafts/d1"
  code "[$m] the owner reads the draft" 200 "${AH[@]}" "$B/act/$p/links/drafts/d1"
  code "[$m] the nearer policy closes it to bob" 404 "${BH[@]}" "$B/act/$p/links/drafts/d1"
  code "[$m] deleting the nearer object is refused" 409 -X DELETE "${AH[@]}" "$B/act/$p/links/drafts"
  body "[$m] ... as governing-anchor" '"restact_code":"governing-anchor"' -X DELETE "${AH[@]}" "$B/act/$p/links/drafts"
  code "[$m] ... and it stays" 200 "${AH[@]}" "$B/act/$p/links/drafts"
  code "[$m] ... so the draft stays closed" 404 "${BH[@]}" "$B/act/$p/links/drafts/d1"
  code "[$m] control: with the draft deleted first" 204 -X DELETE "${AH[@]}" "$B/act/$p/links/drafts/d1"
  code "[$m] ... the nearer object deletes" 204 -X DELETE "${AH[@]}" "$B/act/$p/links/drafts"

  # The matcher `inherited`: an object with a policy of its own keeps the folder's readers.
  code "[$m] alice adds a link with its own policy that names inherited" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"url":"i","$policy":{"read":["owner","inherited"],"write":["owner"],"delete":["owner"]}}' "$B/act/$p/links/i"
  code "[$m] bob reads it" 200 "${BH[@]}" "$B/act/$p/links/i"
  access_bits "[$m] ... and only reads it" '[true,false,false,false]' "${BH[@]}" "$B/act/$p/links/i?meta=access"
  code "[$m] carol gets 404" 404 "${CH[@]}" "$B/act/$p/links/i"
  same_as_get "[$m] ... from the access facet too" "$p/links/i" "${CH[@]}"
  code "[$m] alice stores a binary link" 201 -X PUT "${AH[@]}" -H 'Content-Type: image/png' --data-binary 'PNGDATA' "$B/act/$p/links/bin"
  code "[$m] ... and gives it the same policy" 204 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"read":["owner","inherited"],"write":["owner"],"delete":["owner"]}}' "$B/act/$p/links/bin"
  exact "[$m] bob reads its bytes" 'PNGDATA' "${BH[@]}" "$B/act/$p/links/bin"
  code "[$m] carol gets 404 for them" 404 "${CH[@]}" "$B/act/$p/links/bin"
  if need_js "[$m] inherited, from a verb"; then
    code "[$m] alice deploys a verb that reads the link" 201 -X POST "${AH[@]}" -H 'Content-Type: text/javascript' --data-binary "function invoke(i){ return String(obj.getAt(\"$p/links/i\",\"url\")); }" "$B/act/modules?verb=$p-v:rd&kind=action&lang=text/javascript&$WALL"
    code "[$m] a verb policy with inherited is 400" 400 -X PUT "${AH[@]}" -H "$JA" -d '{"execute":["inherited"]}' "$B/act/$p-v:rd/policy"
    code "[$m] ... and one for the link's readers is stored" 204 -X PUT "${AH[@]}" -H "$JA" -d "{\"execute\":[\"readers:$p/links/i\"]}" "$B/act/$p-v:rd/policy"
    exact "[$m] bob, a reader through the folder, runs it and reads" 'i' "${BH[@]}" -X POST "$B/act/$p-v:rd"
    code "[$m] carol may not run it" 403 -X POST "${CH[@]}" "$B/act/$p-v:rd"
    code "[$m] a property list with inherited is 400" 400 -X PUT "${AH[@]}" -H "$JA" -d '{"dataProperties":[{"name":"n","acl":{"read":["inherited"],"write":["owner"]}}]}' "$B/act/$p-v:rd/props"
  fi

  # A refused policy stores nothing, looked for as the account that would own it.
  for v in '{"write":["owner"]}' '{"inherit":true,"read":["owner"]}' '{"read":["owner"],"inherit":["write"]}'; do
    n=$((n+1))
    body "[$m] 400: $v" '"restact_code":"invalid-input"' -X PUT "${AH[@]}" -H "$JA" -d "{\"\$policy\":$v}" "$B/act/$p/bad$n"
    code "[$m] ... with status 400" 400 -X PUT "${AH[@]}" -H "$JA" -d "{\"\$policy\":$v}" "$B/act/$p/bad$n"
    code "[$m] ... and nothing stored" 404 "${AH[@]}" "$B/act/$p/bad$n"
  done

  need_probe "[$m] a creation reads back its bytes" || return 0
  code "[$m] alice deploys the probe" 201 -X POST "${AH[@]}" -H 'Content-Type: application/wasm' --data-binary @"$OBJ_PROBE" "$B/act/modules?verb=$p/%7Bid%7D:run&kind=action&exec=public&object=allow&$WALL"
  body "[$m] a creation reads back the bytes it set" 'type=text/plain text=own' "${BH[@]}" -X POST --data-binary $'multi\nsetbytes text/plain own\nbytestext' "$B/act/$p/made:run"
}

# object_list_suite <label>: a `$policy` says who lists an object apart from who reads it (ADR-0228). Runs with
# folder rules off.
object_list_suite() {
  local m="$1" AH BH CH EH p="pl" rule v n=0
  AH=(-H "Authorization: Bearer $(mint alice)")
  BH=(-H "Authorization: Bearer $(mint bob)")
  CH=(-H "Authorization: Bearer $(mint carol)")
  EH=(-H "Authorization: Bearer $(mint erin)")
  say "[$m] who may list an object is asked apart from who may read it"
  body "[$m] discovery advertises object-list-policy" '"object-list-policy"' "$B/.well-known/restact"
  rule='{"read":["owner","sub:bob","sub:carol"],"list":["owner","sub:bob","sub:erin"],"write":["owner"],"delete":["owner"]}'
  code "[$m] alice creates $p/doc, read by bob and carol, listed by bob and erin" 201 -X PUT "${AH[@]}" -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$rule}" "$B/act/$p/doc"
  code "[$m] bob, on both lists, reads it" 200 "${BH[@]}" "$B/act/$p/doc"
  body "[$m] ... and finds it with its member count" "\"path\":\"$p/doc\",\"properties\":1" "${BH[@]}" "$B/act?prefix=$p/"
  code "[$m] carol, on read alone, opens it by its path" 200 "${CH[@]}" "$B/act/$p/doc"
  nbody "[$m] ... and does not find it" "$p/doc" "${CH[@]}" "$B/act?prefix=$p/"
  body "[$m] erin, on list alone, finds its path and nothing else" "{\"path\":\"$p/doc\"}" "${EH[@]}" "$B/act?prefix=$p/"
  code "[$m] ... and may not open it" 403 "${EH[@]}" "$B/act/$p/doc"
  body "[$m] ... as forbidden" '"restact_code":"forbidden"' "${EH[@]}" "$B/act/$p/doc"
  code "[$m] ... nor ask what she may do with it" 403 "${EH[@]}" "$B/act/$p/doc?meta=access"
  code "[$m] a caller on neither gets 404" 404 "$B/act/$p/doc"
  nbody "[$m] ... and does not find it" "$p/doc" "$B/act?prefix=$p/"
  body "[$m] ?meta=policy shows the list" '"list":["owner","sub:bob","sub:erin"]' "${AH[@]}" "$B/act/$p/doc?meta=policy"

  rule='{"read":["owner"],"list":["owner","sub:bob"],"write":["owner"],"delete":["owner"],"inherit":["list"]}'
  code "[$m] alice creates a folder that hands its list down" 201 -X PUT "${AH[@]}" -H "$JA" -d "{\"\$policy\":$rule}" "$B/act/$p/dir"
  code "[$m] alice adds a file" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"k":"v"}' "$B/act/$p/dir/a"
  body "[$m] bob finds the file's path" "{\"path\":\"$p/dir/a\"}" "${BH[@]}" "$B/act?prefix=$p/dir/"
  code "[$m] ... and may not open it" 403 "${BH[@]}" "$B/act/$p/dir/a"
  code "[$m] carol gets 404" 404 "${CH[@]}" "$B/act/$p/dir/a"
  body "[$m] ?meta=policy names the folder" "\"listFrom\":\"$p/dir\"" "${AH[@]}" "$B/act/$p/dir/a?meta=policy"
  code "[$m] alice closes a folder inside it" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/$p/dir/shut"
  code "[$m] alice adds a file there" 201 -X PUT "${AH[@]}" -H "$JA" -d '{"k":"v"}' "$B/act/$p/dir/shut/b"
  code "[$m] bob gets 404 for it" 404 "${BH[@]}" "$B/act/$p/dir/shut/b"
  body "[$m] deleting the inner folder would let bob find the file: refused" '"restact_code":"governing-anchor"' -X DELETE "${AH[@]}" "$B/act/$p/dir/shut"
  code "[$m] control: with the file deleted first" 204 -X DELETE "${AH[@]}" "$B/act/$p/dir/shut/b"
  code "[$m] ... the inner folder deletes" 204 -X DELETE "${AH[@]}" "$B/act/$p/dir/shut"

  for v in '{"read":["owner"],"list":[]}' '{"read":["owner"],"list":["readers:pl/doc"]}' '{"read":["owner"],"list":["inherited"]}' '{"read":["owner"],"inherit":["list","list"]}'; do
    n=$((n+1))
    body "[$m] 400: $v" '"restact_code":"invalid-input"' -X PUT "${AH[@]}" -H "$JA" -d "{\"\$policy\":$v}" "$B/act/$p/bad$n"
    code "[$m] ... and nothing stored" 404 "${AH[@]}" "$B/act/$p/bad$n"
  done
}

# object_query_suite <label>: an object path takes no query parameter it did not name (ADR-0216).
object_query_suite() {
  local m="$1" AH BH q v a b
  AH=(-H "Authorization: Bearer $(mint alice)")
  BH=(-H "Authorization: Bearer $(mint bob)")
  local own='{"read":["owner"],"write":["owner"],"delete":["owner"]}' pub='{"read":["public"],"write":["owner"],"delete":["owner"]}'
  say "[$m] query parameters on object paths"
  code "[$m] alice creates oq/hidden" 201 -X PUT "${AH[@]}" -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$own}" "$B/act/oq/hidden"
  code "[$m] alice creates oq/readable" 201 -X PUT "${AH[@]}" -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$pub}" "$B/act/oq/readable"
  refused "[$m] GET refuses zz" zz "${AH[@]}" "$B/act/oq/readable?zz=1"
  code "[$m] HEAD refuses zz too" 400 -I "${AH[@]}" "$B/act/oq/readable?zz=1"
  code "[$m] an empty query is accepted" 200 "${AH[@]}" "$B/act/oq/readable?&"
  for q in input=x read_mask=a prefix=a/ raw=1 after=1 scope=subtree; do
    refused "[$m] GET refuses $q" "${q%=*}" "${AH[@]}" "$B/act/oq/readable?$q"
  done
  # A non-reader cannot tell a hidden object from an absent one.
  a="$(curl -gs -w '\n%{http_code}' "${BH[@]}" "$B/act/oq/hidden?zz=1")"; b="$(curl -gs -w '\n%{http_code}' "${BH[@]}" "$B/act/oq/absent?zz=1")"
  [ "${a//oq\/hidden/oq\/X}" = "${b//oq\/absent/oq\/X}" ] && ok "[$m] hidden and absent answer alike" || bad "[$m] hidden and absent differ: '$a' vs '$b'"
  want_sub "[$m] ... and it is the 404" $'\n404' "$a"
  refused "[$m] a non-writer PUT of the hidden object" zz -X PUT "${BH[@]}" -H "$JA" -d '{"k":"w"}' "$B/act/oq/hidden?zz=1"
  refused "[$m] a create by the same request" zz -X PUT "${BH[@]}" -H "$JA" -d '{"k":"w"}' "$B/act/oq/fresh?zz=1"
  code "[$m] the refused create stored nothing" 404 "${BH[@]}" "$B/act/oq/fresh"
  for q in zz=1 meta=policy; do
    refused "[$m] the owner's PUT refuses $q" "${q%=*}" -X PUT "${AH[@]}" -H "$JA" -d '{"k":"changed"}' "$B/act/oq/hidden?$q"
  done
  body "[$m] the refused writes left the object" '"k":"v"' "${AH[@]}" "$B/act/oq/hidden"
  refused "[$m] DELETE refuses zz" zz -X DELETE "${AH[@]}" "$B/act/oq/hidden?zz=1"
  code "[$m] the object remains" 200 "${AH[@]}" "$B/act/oq/hidden"
  # Restore what an accepted DELETE would have removed, so the later cells answer for themselves.
  curl -s -o /dev/null -X PUT "${AH[@]}" -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$own}" "$B/act/oq/hidden"
  code "[$m] a stranger's DELETE of the hidden object stays 404" 404 -X DELETE "${BH[@]}" "$B/act/oq/hidden?zz=1"
  refused "[$m] a stale If-Match does not outrank the parameter" zz -X PUT "${AH[@]}" -H 'If-Match: "nope"' -H "$JA" -d '{"k":"w"}' "$B/act/oq/hidden?zz=1"
  code "[$m] PATCH with no accessor stays 405" 405 -X PATCH "${AH[@]}" -d x "$B/act/oq/hidden?zz=1"
  for v in GET PUT PATCH POST DELETE; do
    for q in access_token=sekrit access%5Ftoken=sekrit _x=1 %5Fx=1; do
      a="$(curl -gs -w '\n%{http_code}' -X "$v" "${AH[@]}" -H "$JA" -d '{}' "$B/act/oq/readable?$q")"
      case "$a" in *sekrit*) bad "[$m] $v $q echoes the value: $a";; *$'\n400') ok "[$m] $v $q is 400";; *) bad "[$m] $v $q: wanted 400, got $a";; esac
    done
  done
  curl -s -o /dev/null -X PUT "${AH[@]}" -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$pub}" "$B/act/oq/readable"
  code "[$m] an anonymous write stays 401" 401 -X PUT -H "$JA" -d '{}' "$B/act/oq/hidden?zz=1"
  refused "[$m] meta=access takes no raw" raw "${AH[@]}" "$B/act/oq/readable?meta=access&raw=1"
  code "[$m] meta=policy takes raw" 200 "${AH[@]}" "$B/act/oq/readable?meta=policy&raw=1"
  refused "[$m] meta=policy takes no zz" zz "${BH[@]}" "$B/act/oq/hidden?meta=policy&zz=1"
  refused "[$m] a stream refuses zz" zz -m 5 "${AH[@]}" -H 'Accept: text/event-stream' "$B/act/oq/readable?zz=1"
  code "[$m] a stream takes scope" 200 -m 1 "${AH[@]}" -H 'Accept: text/event-stream' "$B/act/oq/readable?scope=subtree"
}

# object_query_governed <label>: a parameter never turns a refused create into another answer (ADR-0216).
object_query_governed() {
  local m="$1" BH a b
  BH=(-H "Authorization: Bearer $(mint bob)")
  say "[$m] query parameters under governed creation"
  a="$(curl -gs -w '\n%{http_code}' -X PUT "${BH[@]}" -H "$JA" -d '{"k":"w"}' "$B/act/oqg/absent")"
  b="$(curl -gs -w '\n%{http_code}' -X PUT "${BH[@]}" -H "$JA" -d '{"k":"w"}' "$B/act/oqg/absent?zz=1")"
  want_sub "[$m] control: the create is refused 403" $'\n403' "$a"
  same_val "[$m] the refused create answers alike with a parameter" "$a" "$b"
}

# A prop: matcher over a list admits each name, and a verb cannot change a list that the object's own
# $policy names (ADR-0042).
member_list_suite() { # member_list_suite <label>
  local p="$1" o="ml-$1/doc" src how
  need_js "[$p] member lists" || return 0
  say "[$p] member lists"
  code "[$p] alice creates an object with a member list" 201 -X PUT "${ALICE_H[@]}" -H "$JA" -d '{"members":["bob",7],"note":"listed-note","$policy":{"read":["owner","prop:members"],"write":["owner","prop:members"],"delete":["owner"]}}' "$B/act/$o"
  body "[$p] a listed name reads" 'listed-note' "${BOB_H[@]}" "$B/act/$o"
  nbody "[$p] another name does not" 'listed-note' "${CAROL_H[@]}" "$B/act/$o"
  code "[$p] a listed name writes" 204 -X PUT "${BOB_H[@]}" -H "$JA" -d '{"by":"bob"}' "$B/act/$o"
  src='function invoke(i){ try{ if(i==="name") obj.set("members","carol"); else if(i==="list") obj.set("members",["carol"]); else obj.remove("members"); return "wrote"; }catch(e){ return String(e&&e.message); } }'
  code "[$p] deploy a verb that changes the list" 201 -X POST "${ALICE_H[@]}" -H 'Content-Type: text/javascript' --data-binary "$src" "$B/act/modules?verb=ml-$p/%7Bid%7D:edit&kind=action&exec=public&lang=text/javascript&$WALL"
  for how in name list remove; do
    for who in alice bob; do
      local h=("${ALICE_H[@]}"); [ "$who" = bob ] && h=("${BOB_H[@]}")
      body "[$p] the verb's $how change is refused to $who" 'forbidden' -X POST "${h[@]}" --data "$how" "$B/act/$o:edit"
    done
  done
  body "[$p] the list is as it was" '"members":["bob",7]' "${ALICE_H[@]}" "$B/act/$o"
  code "[$p] a PUT changes the list" 204 -X PUT "${ALICE_H[@]}" -H "$JA" -d '{"members":["carol"]}' "$B/act/$o"
  nbody "[$p] a removed name reads no more" 'listed-note' "${BOB_H[@]}" "$B/act/$o"
  body "[$p] an added name reads" 'listed-note' "${CAROL_H[@]}" "$B/act/$o"
}

tokens() {
  ALICE_H=(-H "Authorization: Bearer $(mint alice)")
  BOB_H=(-H "Authorization: Bearer $(mint bob)")
  CAROL_H=(-H "Authorization: Bearer $(mint carol)")
}

# ADR-0238: a declared maxBytes refuses a larger value, and still does after a restart.
mb_refused() { # mb_refused <label> <path>
  local got; got="$(curl -gs -w ' %{http_code}' -X PUT -H "$JA" --data '{"title":"abcde"}' "$B/act/$2")"
  case "$got" in
    *'"restact_code":"object-too-large"'*' 413') ok "[$1] a value over maxBytes is 413 object-too-large" ;;
    *) bad "[$1] a value over maxBytes — wanted 413 object-too-large, got '$got'" ;;
  esac
  body "[$1] and the old value is still stored" '"title":"old"' "$B/act/$2"
}
max_bytes_cells() {
  local p="mb-$1" got
  need_js "[$p] maxBytes" || return 0
  code "[$p] deploy $p/{id}:keep" 201 -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "ok"; }' "$B/act/modules?verb=$p/%7Bid%7D:keep&kind=action&lang=text/javascript&$WALL"
  code "[$p] seed $p/o" 201 -X PUT -H "$JA" --data '{"title":"old"}' "$B/act/$p/o"
  got="$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H "$JA" --data '{"dataProperties":[{"name":"title","maxBytes":4,"acl":{"read":["public"],"write":["public"]}}]}' "$B/act/$p/%7Bid%7D:keep/props")"
  # Without the declaration the rows below would test nothing.
  [ "$got" = 204 ] || { bad "[$p] declare maxBytes — wanted 204, got $got"; return 0; }
  ok "[$p] declare maxBytes (HTTP 204)"
  mb_refused "$p" "$p/o"
  restart_host || return 1
  mb_refused "$p after a restart" "$p/o"
  code "[$p] a value that fits is accepted after the restart" 204 -X PUT -H "$JA" --data '{"title":"abcd"}' "$B/act/$p/o"
  body "[$p] and stored" '"title":"abcd"' "$B/act/$p/o"
}

group_1() { # open conditional host: CAS + self-path
  if start_host RESTACT_OBJECT_BINDING=implicit; then
    body "discovery advertises atomic-conditional" '"atomic-conditional"' "$B/.well-known/restact"
    body "discovery advertises object-cas"         '"object-cas"'         "$B/.well-known/restact"
    body "discovery advertises object-self-path"   '"object-self-path"'   "$B/.well-known/restact"
    body "consistency level still conditional"     '"consistency":"conditional"' "$B/.well-known/restact"
    cas_and_self_path_matrix "inproc"
    refused_write_matrix inproc conditional
    rootless_write_matrix inproc conditional
    max_bytes_cells inproc
  fi
  if start_host RESTACT_OBJECT_BINDING=implicit RESTACT_ISOLATION=process; then
    body "discovery advertises object-self-path (isolation)" '"object-self-path"' "$B/.well-known/restact"
    cas_and_self_path_matrix "isolation"
    refused_write_matrix isolation conditional
    rootless_write_matrix isolation conditional
    max_bytes_cells isolation
  fi
}

group_2() { # open atomic-invocation host
  need_js "atomic-invocation matrix" || return 0
  if start_host RESTACT_CONSISTENCY=atomic-invocation RESTACT_OBJECT_BINDING=implicit; then
    atomic_open_matrix "inproc"
    refused_write_matrix inproc atomic-invocation
    rootless_write_matrix inproc atomic-invocation
  fi
  if start_host RESTACT_CONSISTENCY=atomic-invocation RESTACT_OBJECT_BINDING=implicit RESTACT_ISOLATION=process; then
    atomic_open_matrix "isolation"
    refused_write_matrix isolation atomic-invocation
    rootless_write_matrix isolation atomic-invocation
  fi
}

# A code-only write, and a rollback, keep runs_as=owner and the invoker grant. cw-plain is the control.
code_write_options_matrix() {
  local p="$1" mark=zzownernote v1 v2 r route opts want ver hist
  need_js "[$p] code write keeps runs_as and invoker" || return 0
  say "[$p] a code write and a rollback keep runs_as=owner and invoker"
  v1='function invoke(i){ var x=obj.getAt("cw/secret","note"), n=x==null?"none":String(x); return JSON.stringify({v:"v1", note:n, inv:caller.invoker()||null}); }'
  v2="${v1/v1/v2}"
  # cw-plain has no invoker grant, so its code may not ask.
  local ask='caller.invoker()||null'
  code "[$p] alice creates the owner-only object" 201 -X PUT "${ALICE_H[@]}" -H "$JA" -d "{\"note\":\"$mark\",\"\$policy\":{\"read\":[\"owner\"],\"write\":[\"owner\"]}}" "$B/act/cw/secret"
  # seen_by_bob WHAT VERSION ELEVATED: which code ran, and with whose authority and grant.
  seen_by_bob() {
    r="$(curl -gs -X POST "${BOB_H[@]}" "$B/act/$route")"
    want_sub "[$p] $route $1: $2 ran" "\"v\":\"$2\"" "$r"
    if [ "$3" = yes ]; then
      want_sub "[$p] $route $1: bob's call reads as the owner" "$mark" "$r"
      is_pw "[$p] $route $1: the invoker is named" "$(jf inv <<<"$r")"
    else
      want_sub "[$p] $route $1: control, bob reads nothing of alice's" '"note":"none"' "$r"
      want_sub "[$p] $route $1: control, no invoker" '"inv":null' "$r"
    fi
    same_val "[$p] $route $1: the descriptor" "$want" "$(curl -gs "${ALICE_H[@]}" "$B/act/$route/meta" | jq -c '.verb|[.runsAs,.invoker]')"
  }
  for route in cw-owned:run cw-plain:run; do
    case "$route" in
      cw-owned:*) opts='&runs_as=owner&invoker=1'; want='["owner",true]'; ver=yes ;;
      *) opts=; want='[null,null]'; ver=no; v1="${v1/"$ask"/null}"; v2="${v2/"$ask"/null}" ;;
    esac
    code "[$p] alice deploys $route" 201 -X POST "${ALICE_H[@]}" -H 'Content-Type: text/javascript' --data-binary "$v1" "$B/act/modules?verb=$route&kind=action&lang=text/javascript&exec=public&$WALL$opts"
    seen_by_bob "as deployed" v1 "$ver"
    code "[$p] alice replaces the code of $route" 204 -X PUT "${ALICE_H[@]}" -H 'Content-Type: text/javascript' --data-binary "$v2" "$B/act/$route/code"
    seen_by_bob "after a code PUT" v2 "$ver"
    hist="$(curl -gs "${ALICE_H[@]}" "$B/act/$route/history" | jq -c '.history[0]|{sha256,sourceSha256,sourceMediaType}')"
    code "[$p] alice rolls $route back" 204 -X POST "${ALICE_H[@]}" -H "$JA" -d "$hist" "$B/act/$route/rollback"
    seen_by_bob "after a rollback" v1 "$ver"
  done
}

group_3() { # HS256 conditional host: flag-off + runs_as=owner + remove + object-parity
  tokens
  if start_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_CONSISTENCY=conditional; then
    # policy inheritance off: the data plane stays inert (pure data plane, in-process only)
    nbody "[flag-off] feature token absent" "object-policy-inheritance" "$B/.well-known/restact"
    nbody "[flag-off] ... object-create-policy absent" "object-create-policy" "$B/.well-known/restact"
    nbody "[flag-off] ... creator-matcher absent" "creator-matcher" "$B/.well-known/restact"
    local cr_off='{"$policy":{"inherit":true,"read":["owner"],"create":["sub:bob"],"write":["owner"],"delete":["owner"]}}'
    code "[flag-off] create is refused" 400 -X PUT "${ALICE_H[@]}" -H "$JA" -d "$cr_off" "$B/act/cr-off"
    body "[flag-off] ... naming the switch" 'RESTACT_POLICY_INHERITANCE' -X PUT "${ALICE_H[@]}" -H "$JA" -d "$cr_off" "$B/act/cr-off"
    code "[flag-off] ... and stores nothing" 404 "${ALICE_H[@]}" "$B/act/cr-off"
    code "[flag-off] a folder mark is refused" 400 -X PUT "${ALICE_H[@]}" -H "$JA" -d "$ANCHOR_SHARED" "$B/act/piws"
    code "[flag-off] ... and stores nothing" 404 "${ALICE_H[@]}" "$B/act/piws"
    code "[flag-off] alice creates the folder with the same lists" 201 -X PUT "${ALICE_H[@]}" -H "$JA" -d '{"$policy":{"read":["owner","sub:bob"],"write":["owner","sub:bob"],"delete":["owner"]}}' "$B/act/piws"
    code "[flag-off] anyone may first-write under it" 201 -X PUT "${CAROL_H[@]}" -H "$JA" -d '{"body":"x"}' "$B/act/piws/pages/p1"
    code "[flag-off] the child is read by its writer" 200 "${CAROL_H[@]}" "$B/act/piws/pages/p1"
    code "[flag-off] ... not by the folder's owner" 404 "${ALICE_H[@]}" "$B/act/piws/pages/p1"
    code "[flag-off] ... nor anonymously" 404 "$B/act/piws/pages/p1"
    nbody "[flag-off] no source field in ?meta=policy" '"source"' "${ALICE_H[@]}" "$B/act/piws?meta=policy"
    if need_js "[rao] runs_as=owner self-path"; then
      RAO='function invoke(i){ return JSON.stringify({p: obj.path(), as: caller.subject()}); }'
      code "[rao] alice deploys rao/{id}:where runs_as=owner" 201 "${ALICE_H[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$RAO" "$B/act/modules?verb=rao/%7Bid%7D:where&kind=function&lang=text/javascript&runs_as=owner&exec=public&$WALL"
      code "[rao] alice deploys rao/{id}:plain" 201 "${ALICE_H[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$RAO" "$B/act/modules?verb=rao/%7Bid%7D:plain&kind=function&lang=text/javascript&exec=public&$WALL"
      local r1 r2 rp
      r1="$(curl -gs "${BOB_H[@]}" "$B/act/rao/x1:where")"; r2="$(curl -gs "${ALICE_H[@]}" "$B/act/rao/x2:where")"; rp="$(curl -gs "${BOB_H[@]}" "$B/act/rao/x1:plain")"
      same_val "[rao] bob invoke reads rao/x1" 'rao/x1' "$(jf p <<<"$r1")"
      same_val "[rao] alice invoke reads rao/x2" 'rao/x2' "$(jf p <<<"$r2")"
      is_pw "[rao] bob switched frame reads pairwise id" "$(jf as <<<"$r1")"
      same_val "[rao] bob switched reads what alice reads" "$(jf as <<<"$r2")" "$(jf as <<<"$r1")"
      is_pw "[rao] bob unswitched reads pairwise id" "$(jf as <<<"$rp")"
      differ_val "[rao] control: bob unswitched differs from owner" "$(jf as <<<"$rp")" "$(jf as <<<"$r1")"
    fi
    code_write_options_matrix "inproc"
    remove_matrix "inproc"
    private_object_suite "inproc"
    object_list_suite "inproc"
    keyed_refusal_matrix "inproc-conditional"
    object_refusal_matrix "inproc-conditional"
    hidden_cap_matrix "inproc"
    hidden_swap_matrix "inproc"
    member_list_suite "inproc"
    # The restart is this leg's own, so the persistence cells never depend on a later group's restart.
    code "[rm-persist] seed persist/p" 201 "${ALICE_H[@]}" -X PUT -H "$JA" -d '{"a":"1","b":"2"}' "$B/act/persist/p"
    code "[rm-persist] remove b" 204 "${ALICE_H[@]}" -X PUT -H "$JA" -d '{"b":null}' "$B/act/persist/p"
    if restart_host; then
      body  "[rm-persist] a is still there after restart" '"a":"1"' "${ALICE_H[@]}" "$B/act/persist/p"
      nbody "[rm-persist] b is still gone after restart" '"b"'     "${ALICE_H[@]}" "$B/act/persist/p"
    fi
    object_parity_suite "inproc/conditional" RESTACT_CONSISTENCY=conditional
  fi
  if start_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_CONSISTENCY=conditional RESTACT_ISOLATION=process; then
    code_write_options_matrix "isolation"
    remove_matrix "isolation"
    private_object_suite "isolation"
    object_list_suite "isolation"
    keyed_refusal_matrix "isolation-conditional"
    object_refusal_matrix "isolation-conditional"
    hidden_cap_matrix "isolation"
    hidden_swap_matrix "isolation"
    member_list_suite "isolation"
    object_parity_suite "isolation/conditional" RESTACT_CONSISTENCY=conditional RESTACT_ISOLATION=process
  fi
  count_cap_matrix "inproc"
  count_cap_matrix "isolation" RESTACT_ISOLATION=process
  count_cap_matrix "isolation-atomic" RESTACT_ISOLATION=process RESTACT_CONSISTENCY=atomic-invocation
}

group_4() { # HS256 atomic-invocation host: inherited holder gate + object-parity
  tokens
  if start_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_CONSISTENCY=atomic-invocation; then
    atomic_inherit_leg "inproc+auth"
    keyed_refusal_matrix "inproc-atomic"
    object_refusal_matrix "inproc-atomic"
    object_parity_suite "inproc/atomic-invocation" RESTACT_CONSISTENCY=atomic-invocation
  fi
  if start_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_CONSISTENCY=atomic-invocation RESTACT_ISOLATION=process; then
    atomic_inherit_leg "isolation+auth"
    keyed_refusal_matrix "isolation-atomic"
    object_refusal_matrix "isolation-atomic"
    object_parity_suite "isolation/atomic-invocation" RESTACT_CONSISTENCY=atomic-invocation RESTACT_ISOLATION=process
  fi
}

group_5() { # HS256 + policy inheritance: policy-inheritance + gate-off + identity-scrub
  tokens
  if start_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 RESTACT_MAX_SCHEDULES=1 RESTACT_MAX_SUBSCRIPTIONS=1; then
    policy_inheritance_suite "in-process"
    create_right_suite "in-process" conditional
    nested_anchor_suite "in-process"
    foreign_policy_suite "in-process"
    access_facet_suite "inproc"
    object_query_suite "inproc"
    live_create_delete_suite "in-process"
    create_race_suite "in-process"
    # governed creation off (inheritance on, gate off)
    nbody "[gate-off] feature token absent" "governed-creation" "$B/.well-known/restact"
    code "[gate-off] alice PUT zzz/never/seen (no \$policy) -> 201" 201 -X PUT "${ALICE_H[@]}" -H "$JA" -d '{"body":"squat"}' "$B/act/zzz/never/seen"
    identity_scrub_suite "inproc" RESTACT_MAX_SCHEDULES=1 RESTACT_MAX_SUBSCRIPTIONS=1
    hidden_refusal_matrix "inproc"
  fi
  if start_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 RESTACT_ISOLATION=process RESTACT_MAX_SCHEDULES=1 RESTACT_MAX_SUBSCRIPTIONS=1; then
    create_right_suite "isolation" conditional
    nested_anchor_suite "isolation"
    foreign_policy_suite "isolation"
    live_create_delete_suite "isolation"
    create_race_suite "isolation"
    identity_scrub_suite "isolation" RESTACT_ISOLATION=process RESTACT_MAX_SCHEDULES=1 RESTACT_MAX_SUBSCRIPTIONS=1
    hidden_refusal_matrix "isolation"
    access_facet_suite "isolation"
    object_query_suite "isolation"
  fi
}

group_6() { # HS256 + governed creation: governed-creation + unreadable-write, both levels and backends
  local lvl
  for lvl in conditional atomic-invocation; do
    if start_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 RESTACT_GOVERNED_CREATION=1 RESTACT_CONSISTENCY="$lvl"; then
      [ "$lvl" = conditional ] && governed_creation_suite "in-process"
      [ "$lvl" = conditional ] && object_query_governed "in-process"
      atomic_write_leg "inproc+$lvl"
      [ "$lvl" = atomic-invocation ] && create_right_suite "in-process" "$lvl"
    fi
    if start_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 RESTACT_GOVERNED_CREATION=1 RESTACT_CONSISTENCY="$lvl" RESTACT_ISOLATION=process; then
      [ "$lvl" = conditional ] && object_query_governed "isolation"
      atomic_write_leg "isolation+$lvl"
      [ "$lvl" = atomic-invocation ] && create_right_suite "isolation" "$lvl"
    fi
  done
}

group_7() { # D2 boot interlock: governed creation without policy inheritance refuses to start
  local ec BOOT_PID
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-cas-d2.XXXXXX")"
  env RESTACT_JWT_SECRET="$SECRET" RESTACT_DATA_DIR="$DATA" RESTACT_GOVERNED_CREATION=1 ./target/debug/restactd >"$LOG" 2>&1 &
  BOOT_PID=$!
  if ! test_host_wait_exit "$BOOT_PID" 60 curl -sf -m 2 "$B/healthz"; then
    bad "D2: RESTACT_GOVERNED_CREATION=1 without RESTACT_POLICY_INHERITANCE=1 must refuse to boot: $(test_host_not_refused "$LOG")"
  else
    ec=$TEST_HOST_EXIT
    [ "$ec" != "0" ] && ok "D2: misconfigured boot refused (exit $ec)" || bad "D2: process exited 0 without serving"
    grep -q "RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1" "$LOG" \
      && ok "D2: fatal message names RESTACT_POLICY_INHERITANCE" \
      || bad "D2: fatal message did not name RESTACT_POLICY_INHERITANCE ($LOG)"
  fi
  HOST=
}

group_8() { # strict binding: identity-scrub of a refused deploy
  need_js "[strict] identity-scrub" || return 0
  start_host RESTACT_OBJECT_BINDING=strict RESTACT_JWT_SECRET="$SECRET" RESTACT_POLICY_INHERITANCE=1 || return 1
  local sb_body sb_st
  curl -gs -o /dev/null -X PUT -H "Authorization: Bearer $(mint "$OWN")" -H "$JA" \
    --data '{"k":"x","$policy":{"read":["public"],"write":["owner"]}}' "$B/act/anch"
  sb_body="$(curl -gs -w '\n%{http_code}' -H "Authorization: Bearer $(mint "$MARK")" -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$JS_NOP" "$B/act/modules?verb=anch:mine&kind=action&lang=text/javascript&$WALL")"
  sb_st="${sb_body##*$'\n'}"; sb_body="${sb_body%$'\n'*}"
  [ "$sb_st" = 403 ] && ok "[strict] deploy onto anch provoked (HTTP 403)" || bad "[strict] deploy onto anch wanted 403, got $sb_st: $sb_body"
  scrub_clean "[strict] deploy onto anch body" "$sb_body"
}

# refused_boot VAR VALUE LABEL [KEY=VAL...] : a host holding VAR=VALUE exits non-zero, naming VAR.
refused_boot() {
  local var="$1" val="$2" what="$3" BOOT_PID; shift 3
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-cas-allow.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" "$@" "$var=$val" ./target/debug/restactd >"$LOG" 2>&1 &
  BOOT_PID=$!
  if ! test_host_wait_exit "$BOOT_PID" 60 curl -sf -m 2 "$B/healthz"; then
    bad "$var $what must refuse to boot: $(test_host_not_refused "$LOG")"
  elif [ "$TEST_HOST_EXIT" != 0 ] && grep -q "$var" "$LOG"; then
    ok "$var $what refuses to boot (exit $TEST_HOST_EXIT)"
  else
    bad "$var $what: exit $TEST_HOST_EXIT, or the refusal does not name $var ($LOG)"
  fi
}

# allow_cells LABEL [KEY=VAL...] : RESTACT_CREATION_ALLOW over HTTP, on one backend.
allow_cells() {
  local p="$1" ah bh r; shift
  start_host RESTACT_OBJECT_BINDING=implicit RESTACT_JWT_SECRET="$SECRET" RESTACT_CREATION_ALLOW=sub:alice "$@" || return 1
  ah="Authorization: Bearer $(mint alice)"; bh="Authorization: Bearer $(mint bob)"
  code "[$p] an unlisted account creates nothing" 403 -X PUT -H "$bh" -H "$JA" --data '{"k":"v"}' "$B/act/mine/bob"
  code "[$p] the refused object is absent" 404 -H "$bh" "$B/act/mine/bob"
  code "[$p] a listed account creates" 201 -X PUT -H "$ah" -H "$JA" --data '{"k":"v"}' "$B/act/mine/alice"
  grep -q 'RESTACT_CREATION_ALLOW' "$LOG" && ok "[$p] boot says the list decides every creation" \
    || bad "[$p] no boot line names RESTACT_CREATION_ALLOW with policy inheritance off"
  need_js "[$p] a verb's creation" || return 0
  code "[$p] deploy maker:make" 201 -X POST -H "$ah" -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ try { obj.setAt(i,"k","v"); return "made"; } catch(e) { return "refused:"+String(e.message); } }' \
    "$B/act/modules?verb=maker:make&kind=action&lang=text/javascript&exec=public&$WALL"
  r="$(curl -gs -X POST -H "$bh" --data-binary 'made/bob' "$B/act/maker:make")"
  case "$r" in *RESTACT_CREATION_ALLOW*) ok "[$p] a verb run by an unlisted account is refused";;
    *) bad "[$p] a verb run by an unlisted account: $r";; esac
  code "[$p] the verb created nothing" 404 -H "$bh" "$B/act/made/bob"
  r="$(curl -gs -X POST -H "$ah" --data-binary 'made/alice' "$B/act/maker:make")"
  case "$r" in *made*) ok "[$p] a verb run by a listed account creates";; *) bad "[$p] a listed account's verb: $r";; esac
}

group_9() { # RESTACT_CREATION_ALLOW / RESTACT_REGISTRATION_ALLOW: boot refusals, boot line, both backends
  local var jwt="RESTACT_JWT_SECRET=$SECRET"
  for var in RESTACT_CREATION_ALLOW RESTACT_REGISTRATION_ALLOW; do
    refused_boot "$var" ''                "empty"                        "$jwt"
    refused_boot "$var" '  '              "blank"                        "$jwt"
    refused_boot "$var" $'sub:\xff'       "not Unicode"                  "$jwt"
    refused_boot "$var" 'nonsense'        "with an unknown matcher"      "$jwt"
    refused_boot "$var" 'sub:alice,owner' "naming owner"                 "$jwt"
    refused_boot "$var" 'prop:x'          "naming prop:"                 "$jwt"
    refused_boot "$var" 'readers:x'       "naming readers:"              "$jwt"
    refused_boot "$var" 'sub:anonymous'   "naming sub:anonymous"         "$jwt"
    refused_boot "$var" 'sub:'            "with an empty sub:"           "$jwt"
    refused_boot "$var" 'sub:alice'       "with no authentication set up"
  done
  allow_cells "allow"
  allow_cells "allow-isolation" RESTACT_ISOLATION=process
}

probe_build

# run_group NAME FN: a group that returns non-zero is recorded as failed; the run continues.
run_group() {
  local name="$1"; shift
  say "=== $name ==="
  "$@" || bad "group '$name' did not finish"
}
run_group "Group 1: open conditional host (CAS + self-path)"                       group_1
run_group "Group 2: open atomic-invocation host"                                    group_2
run_group "Group 3: HS256 conditional host (flag-off + runs_as=owner + remove + object-parity)" group_3
run_group "Group 4: HS256 atomic-invocation host (inherited holder gate + object-parity)"        group_4
run_group "Group 5: HS256 + policy inheritance (policy-inheritance + gate-off + identity-scrub)" group_5
run_group "Group 6: HS256 + governed creation (governed-creation + unreadable-write)"           group_6
run_group "Group 7: governed-creation boot interlock"                               group_7
run_group "Group 8: strict-binding identity-scrub"                                  group_8
run_group "Group 9: creation and registration allow lists"                          group_9

say "Results: $PASS passed, $FAIL failed, $SKIPPED skipped"
[ "$FAIL" -eq 0 ] || exit 1
