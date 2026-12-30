#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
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
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
JA='Content-Type: application/json'
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init accessor; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
# -g (globoff): keep curl from glob-expanding the `{id}` in bound-verb routes.
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }
hdr()  { local d="$1" w="$2"; shift 2; local h; h="$(curl -gs -o /dev/null -D - "$@")"; case "$h" in *"$w"*) ok "$d";; *) bad "$d — wanted header *$w*";; esac; }
# refused <desc> <name> curl-args: 400 invalid-input whose detail and errors[0] name the query parameter.
refused() {
  local d="$1" w="$2"; shift 2; local g c; g="$(curl -gs -w '\n%{http_code}' "$@")"; c="${g##*$'\n'}"; g="${g%$'\n'*}"
  if [ "$c" = 400 ] && printf '%s' "$g" | jq -e --arg n "$w" --arg q "'" '.restact_code == "invalid-input" and .errors[0].source.parameter == $n and (.detail | contains($q + $n + $q))' >/dev/null 2>&1
  then ok "$d (400 names $w)"; else bad "$d — wanted 400 naming '$w', got $c $g"; fi
}

# suite_query_names <label>: a dispatched accessor takes only the parameters its kind allows (ADR-0216).
suite_query_names() {
  local m="$1" q
  say "[$m] query parameters on accessor-dispatched object paths"
  local JSH='Content-Type: text/javascript' JSR=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
  local PYR="${RESTACT_PY_RUNNER_WASM:-examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"
  code "[$m] deploy qa/{id}:get (component)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=qa/{id}:get&kind=function&$WALL"
  body  "[$m] component :get takes input" '3' "$B/act/qa/1?input=a%20b%20c"
  refused "[$m] component :get refuses zz" zz "$B/act/qa/1?zz=1"
  refused "[$m] component :get refuses zz beside input" zz "$B/act/qa/1?input=a&zz=1"
  refused "[$m] component :get refuses raw" raw "$B/act/qa/1?raw=1"
  code "[$m] deploy ql/{id}:list" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=ql/{id}:list&kind=function&$WALL"
  body "[$m] control: :list runs" '1' "$B/act/ql/1?input=a"
  refused "[$m] :list refuses a listing name" prefix "$B/act/ql/1?prefix=a/"

  code "[$m] seed qu/1" 201 -X PUT -H "$JA" -d '{"k":"0"}' "$B/act/qu/1"
  code "[$m] deploy qu/{id}:update (component)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=qu/{id}:update&kind=action&$WALL"
  for q in input=x zz=1 meta=policy; do
    refused "[$m] component :update refuses $q" "${q%=*}" -X PUT --data-binary 'set k v' "$B/act/qu/1?$q"
  done
  body "[$m] the refused updates wrote nothing" '"k":"0"' "$B/act/qu/1"
  body "[$m] control: :update with no parameter runs" 'ok' -X PUT --data-binary 'set k v' "$B/act/qu/1"
  body "[$m] ... and writes" '"k":"v"' "$B/act/qu/1"
  local g; g="$(curl -gs -w '\n%{http_code}' -X PUT -H 'If-Match: "x"' --data-binary 'set k p' "$B/act/qu/1?zz=1")"
  case "$g" in *"'zz'"*) bad "[$m] a precondition on an accessor write keeps its own 400: $g";; *$'\n400') ok "[$m] a precondition on an accessor write keeps its own 400";; *) bad "[$m] precondition on an accessor write: wanted 400, got $g";; esac

  if [ ! -f "$JSR" ]; then
    if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then bad "[$m] JS runner missing ($JSR)"; else say "[$m] skip: JS runner not built"; fi
  else
    code "[$m] deploy qj/{id}:get (JS)" 201 -X POST -H "$JSH" --data-binary 'function invoke(i){ return "ran:" + i; }' "$B/act/modules?verb=qj/{id}:get&kind=function&exec=public&lang=text/javascript&$WALL"
    body "[$m] JS :get takes input" 'ran:x' "$B/act/qj/1?input=x"
    refused "[$m] JS :get refuses zz" zz "$B/act/qj/1?input=x&zz=1"
    nbody "[$m] the refused JS :get did not run" 'ran:' "$B/act/qj/1?input=x&zz=1"
    code "[$m] seed qs/1" 201 -X PUT -H "$JA" -d '{"k":"0"}' "$B/act/qs/1"
    code "[$m] deploy qs/{id}:update (JS)" 201 -X POST -H "$JSH" --data-binary 'function invoke(i){ obj.set("ran", "1"); return "ok"; }' "$B/act/modules?verb=qs/{id}:update&kind=action&exec=public&lang=text/javascript&$WALL"
    refused "[$m] JS :update refuses input" input -X PUT -d x "$B/act/qs/1?input=x"
    refused "[$m] JS :update refuses zz" zz -X PUT -d x "$B/act/qs/1?zz=1"
    nbody "[$m] the refused JS :update wrote nothing" '"ran"' "$B/act/qs/1"
    code "[$m] seed qd/1" 201 -X PUT -H "$JA" -d '{"k":"0"}' "$B/act/qd/1"
    code "[$m] deploy qd/{id}:delete (JS)" 201 -X POST -H "$JSH" --data-binary 'function invoke(i){ return "ran:" + i; }' "$B/act/modules?verb=qd/{id}:delete&kind=action&exec=public&lang=text/javascript&$WALL"
    local plain with
    plain="$(curl -gs -w '\n%{http_code}' -X DELETE "$B/act/qd/1")"
    with="$(curl -gs -w '\n%{http_code}' -X DELETE "$B/act/qd/1?_cascade=refuse")"
    case "$plain" in ran:*200) ok "[$m] JS :delete serves the DELETE";; *) bad "[$m] JS :delete did not serve the DELETE: $plain";; esac
    [ "$with" = "$plain" ] && ok "[$m] JS :delete runs under ?_cascade=refuse and does not see it" || bad "[$m] ?_cascade=refuse on JS :delete: '$with' vs '$plain'"
    code "[$m] qd/1 stays" 200 "$B/act/qd/1"
  fi
  if [ -f "$PYR" ]; then
    code "[$m] deploy qp/{id}:get (Python)" 201 -X POST -H 'Content-Type: text/x-python' --data-binary $'def invoke(i):\n    return "ran:" + i\n' "$B/act/modules?verb=qp/{id}:get&kind=function&exec=public&lang=text/x-python&$WALL"
    body "[$m] Python :get takes input" 'ran:x' "$B/act/qp/1?input=x"
    refused "[$m] Python :get refuses zz" zz "$B/act/qp/1?input=x&zz=1"
  elif [ "${RESTACT_REQUIRE_PY:-0}" = 1 ]; then bad "[$m] Python runner missing ($PYR)"
  fi
}
# suite_overlap <label>: a data property rule overlapping another verb's is stored with the warning, and
# `:verb/history` lists the other (ADR-0220).
suite_overlap() {
  local m="$1" v g P='{"dataProperties":[{"name":"count"}]}'
  say "[$m] overlapping data property rules"
  for v in 'ovl/x:a' 'ovl/{id}:b'; do
    code "[$m] deploy $v" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=$v&kind=action&$WALL"
  done
  g="$(curl -gs -o /dev/null -D - -X PUT -H "$JA" -d "$P" "$B/act/ovl/x:a/props" | tr -d '\r')"
  case "$g" in *" 204 "*) ok "[$m] the first declaration is stored";; *) bad "[$m] the first declaration: wanted 204, got $g";; esac
  case "$g" in *property-overlap*) bad "[$m] the first declaration carries no warning: $g";; *) ok "[$m] the first declaration carries no warning";; esac
  g="$(curl -gs -o /dev/null -D - -X PUT -H "$JA" -d "$P" "$B/act/ovl/{id}:b/props" | tr -d '\r')"
  case "$g" in *" 204 "*) ok "[$m] the overlapping declaration is stored";; *) bad "[$m] the overlapping declaration: wanted 204, got $g";; esac
  case "$g" in *"restact-warning: property-overlap"*) ok "[$m] ... with the property-overlap warning";; *) bad "[$m] no property-overlap warning: $g";; esac
  g="$(curl -gs "$B/act/ovl/{id}:b/history")"
  if printf '%s' "$g" | jq -e '.propertyOverlaps == [{"name":"count","kind":"same-level","route":"ovl/x:a"}] and (has("propertyOverlapsTruncated") | not)' >/dev/null 2>&1
  then ok "[$m] history lists the overlapped rule"; else bad "[$m] history list: $g"; fi
}
# suite_addup <label>: two declarations of one name at one level apply together (ADR-0220). The host runs
# with authentication; `au-hi` owns `au` and the wide verb, `au-lo` owns `au/sub` and the specific one.
JWT_KEY="accessor-test-$$-padding-to-thirty-two-bytes"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
au_bearer() {
  local h p s
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '{"sub":"%s","exp":%s}' "$1" "$(( $(date +%s) + 3600 ))" | b64url)
  s=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$JWT_KEY" -binary | b64url)
  printf 'Authorization: Bearer %s.%s.%s' "$h" "$p" "$s"
}
suite_addup() {
  local m="$1" A who q
  say "[$m] two declarations of one data property apply together"
  local hi lo wide spec both
  hi="$(au_bearer au-hi)"; lo="$(au_bearer au-lo)"
  wide="$(au_bearer c-wide)"; spec="$(au_bearer c-spec)"; both="$(au_bearer c-both)"
  code "[$m] seed au" 201 -X PUT -H "$hi" -H "$JA" -d '{"$policy":{"read":["public"],"write":["owner","sub:au-lo"],"delete":["owner"]}}' "$B/act/au"
  A='{"$policy":{"read":["public"],"write":["owner","sub:c-wide","sub:c-spec","sub:c-both"],"delete":["owner"]},"r":"v1","w":"v1","f":"v1","g":"v1","s":"inst"}'
  code "[$m] seed au/sub" 201 -X PUT -H "$lo" -H "$JA" -d "$A" "$B/act/au/sub"
  code "[$m] deploy au/sub:spec" 201 -X POST -H "$lo" -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=au/sub:spec&kind=action&exec=public&$WALL"
  code "[$m] deploy au/{id}:wide" 201 -X POST -H "$hi" -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=au/{id}:wide&kind=action&exec=public&$WALL"
  local both_w='["sub:c-wide","sub:c-both"]' both_s='["sub:c-spec","sub:c-both"]' P
  P="{\"dataProperties\":[{\"name\":\"r\",\"acl\":{\"read\":$both_s,\"write\":[\"owner\"]}},{\"name\":\"w\",\"acl\":{\"read\":[\"public\"],\"write\":$both_s}},{\"name\":\"f\",\"acl\":{\"read\":[\"public\"],\"write\":[\"public\"]}},{\"name\":\"g\",\"acl\":{\"read\":[\"public\"],\"write\":[\"public\"]}},{\"name\":\"s\",\"scope\":\"shared\",\"acl\":{\"read\":[\"public\"],\"write\":[\"public\"]}}]}"
  code "[$m] the specific declarations" 204 -X PUT -H "$lo" -H "$JA" -d "$P" "$B/act/au/sub:spec/props"
  P="{\"dataProperties\":[{\"name\":\"r\",\"acl\":{\"read\":$both_w,\"write\":[\"owner\"]}},{\"name\":\"w\",\"acl\":{\"read\":[\"public\"],\"write\":$both_w}},{\"name\":\"f\",\"final\":true,\"acl\":{\"read\":[\"public\"],\"write\":[\"public\"]}},{\"name\":\"g\",\"final\":true,\"acl\":{\"read\":[\"public\"],\"write\":[\"public\"]}},{\"name\":\"s\",\"acl\":{\"read\":[\"public\"],\"write\":[\"public\"]}}]}"
  code "[$m] the wide declarations, the higher owner's" 204 -X PUT -H "$hi" -H "$JA" -d "$P" "$B/act/au/{id}:wide/props"

  body  "[$m] read: a caller both lists admit sees the value" '"r":"v1"' -H "$both" "$B/act/au/sub"
  code  "[$m] read: the object is readable to the specific list's caller" 200 -H "$spec" "$B/act/au/sub"
  nbody "[$m] read: admitted by the specific list only" '"r":' -H "$spec" "$B/act/au/sub"
  code  "[$m] read: the object is readable to the wide list's caller" 200 -H "$wide" "$B/act/au/sub"
  nbody "[$m] read: admitted by the wide list only" '"r":' -H "$wide" "$B/act/au/sub"
  body  "[$m] verb read: a caller both lists admit" 'v1' -X POST -H "$both" --data-binary 'get r' "$B/act/au/sub:spec"
  body  "[$m] verb read: admitted by the specific list only" '<none>' -X POST -H "$spec" --data-binary 'get r' "$B/act/au/sub:spec"
  body  "[$m] verb read: admitted by the wide list only" '<none>' -X POST -H "$wide" --data-binary 'get r' "$B/act/au/sub:spec"
  body  "[$m] instance over shared: the stored instance value is served" '"s":"inst"' -H "$both" "$B/act/au/sub"
  for q in spec wide; do
    who="${!q}"
    curl -gs -o /dev/null -X PUT -H "$who" -H "$JA" -d '{"w":"data-plane"}' "$B/act/au/sub"
    body "[$m] write: PUT by a caller the $q list alone admits stores nothing" '"w":"v1"' -H "$both" "$B/act/au/sub"
    curl -gs -o /dev/null -X PUT -H "$both" -H "$JA" -d '{"w":"v1"}' "$B/act/au/sub"
    curl -gs -o /dev/null -X POST -H "$who" --data-binary 'set w bound' "$B/act/au/sub:spec"
    body "[$m] write: bound set by a caller the $q list alone admits stores nothing" '"w":"v1"' -H "$both" "$B/act/au/sub"
    curl -gs -o /dev/null -X PUT -H "$both" -H "$JA" -d '{"w":"v1"}' "$B/act/au/sub"
  done
  curl -gs -o /dev/null -X POST -H "$both" --data-binary 'set w v2' "$B/act/au/sub:spec"
  body "[$m] write: a caller both lists admit writes" '"w":"v2"' -H "$both" "$B/act/au/sub"
  curl -gs -o /dev/null -X PUT -H "$both" -H "$JA" -d '{"f":"v2"}' "$B/act/au/sub"
  body "[$m] final on one declaration: PUT stores nothing" '"f":"v1"' -H "$both" "$B/act/au/sub"
  curl -gs -o /dev/null -X POST -H "$both" --data-binary 'set g v2' "$B/act/au/sub:spec"
  body "[$m] final on one declaration: bound set stores nothing" '"g":"v1"' -H "$both" "$B/act/au/sub"
  curl -gs -o /dev/null -X POST -H "$both" --data-binary 'set s v2' "$B/act/au/sub:spec"
  body "[$m] instance over shared: a write goes to the instance" '"s":"v2"' -H "$both" "$B/act/au/sub"
  suite_addup_pattern "$m"
}
# suite_addup_pattern <label>: `au/{id}:plain` declares nothing and uses the shared state `au/{id}:decl`
# declares for the same pattern.
suite_addup_pattern() {
  local m="$1" v P hi spec both d='au/sub:decl' p='au/sub:plain'
  hi="$(au_bearer au-hi)"; spec="$(au_bearer c-spec)"; both="$(au_bearer c-both)"
  for v in decl plain; do
    code "[$m] deploy au/{id}:$v" 201 -X POST -H "$hi" -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=au/{id}:$v&kind=action&exec=public&$WALL"
  done
  local pub='{"read":["public"],"write":["public"]}' one='{"read":["sub:c-both"],"write":["sub:c-both"]}'
  P="{\"dataProperties\":[{\"name\":\"h\",\"scope\":\"shared\",\"acl\":$pub},{\"name\":\"k\",\"scope\":\"shared\",\"final\":true,\"acl\":$pub},{\"name\":\"l\",\"scope\":\"shared\",\"final\":true,\"acl\":$pub},{\"name\":\"q\",\"scope\":\"shared\",\"acl\":$one}]}"
  code "[$m] the shared declarations" 204 -X PUT -H "$hi" -H "$JA" -d "$P" "$B/act/au/{id}:decl/props"
  for v in h k q; do
    code "[$m] the declaring verb sets $v" 200 -X POST -H "$both" --data-binary "set $v v1" "$B/act/$d"
  done

  body "[$m] shared, undeclared: get" 'v1' -X POST -H "$both" --data-binary 'get h' "$B/act/$p"
  body "[$m] shared, undeclared: get-at from elsewhere agrees" 'v1' -X POST -H "$both" --data-binary 'getat au/sub h' "$B/act/au/elsewhere:plain"
  body "[$m] shared, undeclared: get by an admitted reader" 'v1' -X POST -H "$both" --data-binary 'get q' "$B/act/$p"
  for v in "$d" "$p"; do
    body "[$m] $v: get by an excluded reader" '<none>' -X POST -H "$spec" --data-binary 'get q' "$B/act/$v"
    code "[$m] $v: set by an excluded writer" 403 -X POST -H "$spec" --data-binary 'set q v2' "$B/act/$v"
    code "[$m] $v: set of a set final value" 409 -X POST -H "$both" --data-binary 'set k v2' "$B/act/$v"
  done
  body "[$m] the refused sets of q stored nothing" 'v1' -X POST -H "$both" --data-binary 'get q' "$B/act/$d"
  body "[$m] the refused sets of k stored nothing" 'v1' -X POST -H "$both" --data-binary 'get k' "$B/act/$d"
  code "[$m] shared, undeclared: first set of a final value" 200 -X POST -H "$both" --data-binary 'set l v1' "$B/act/$p"
  code "[$m] ... then it is write-once" 409 -X POST -H "$both" --data-binary 'set l v2' "$B/act/$p"
  body "[$m] ... and holds the first value" 'v1' -X POST -H "$both" --data-binary 'get l' "$B/act/$d"
  body "[$m] shared, undeclared: a get later in the call sees the set" $'ok\nv3' -X POST -H "$both" --data-binary $'multi\nset h v3\nget h' "$B/act/$p"
  body "[$m] ... which every object of the pattern reads" 'v3' -X POST -H "$both" --data-binary 'get h' "$B/act/au/two:decl"
  nbody "[$m] ... and the object does not store" '"h":"v3"' -H "$both" "$B/act/au/sub"
}
# Exact membership in an obj-probe `props=[a,b] children=[..] verbs=[..]` line (a substring
# match would confuse `sec` with `secret`). Both refuse a response with no `props=[` at all,
# so a failed call can never pass vacuously.
prop_list() { printf '%s' "$1" | sed -n 's/.*props=\[\([^]]*\)\].*/\1/p'; }
has_prop()   { local d="$1" w="$2"; shift 2; local g l; g="$(curl -gs "$@")"; case "$g" in *"props=["*) ;; *) bad "$d — no shape in '$g'"; return;; esac; l="$(prop_list "$g")"; case ",$l," in *",$w,"*) ok "$d";; *) bad "$d — '$w' not in props [$l]";; esac; }
lacks_prop() { local d="$1" w="$2"; shift 2; local g l; g="$(curl -gs "$@")"; case "$g" in *"props=["*) ;; *) bad "$d — no shape in '$g'"; return;; esac; l="$(prop_list "$g")"; case ",$l," in *",$w,"*) bad "$d — '$w' unexpectedly in props [$l]";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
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

etag_of() { curl -gs -o /dev/null -D - "$@" | tr -d '\r' | sed -n 's/^[Ee][Tt]ag: //p'; }

# allow_is <label> <want> <path> [refused method...]: OPTIONS and each 405 name exactly <want>.
allow_is() {
  local d="$1" w="$2" u="$B/act/$3" g m; shift 3
  g="$(curl -gs -o /dev/null -D - -X OPTIONS "$u" | tr -d '\r' | sed -n 's/^[Aa]llow: //p')"
  [ "$g" = "$w" ] && ok "$d: OPTIONS" || bad "$d: OPTIONS Allow wanted '$w', got '$g'"
  for m in "$@"; do
    g="$(curl -gs -o /dev/null -D - -X "$m" --data-binary x "$u" | tr -d '\r')"
    case "$g" in *" 405 "*) ok "$d: $m is 405";; *) bad "$d: $m wanted 405";; esac
    g="$(printf '%s\n' "$g" | sed -n 's/^[Aa]llow: //p')"
    [ "$g" = "$w" ] && ok "$d: the $m 405 Allow" || bad "$d: the $m 405 Allow wanted '$w', got '$g'"
  done
}

# suite <backend-label> — the full ADR-0031 matrix, parameterized only by the label.
suite() {
  local m="$1"

  say "[$m] Object-level policy (\$policy gates CRUD)"
  code "[$m] PUT priv/1 data -> 201"            201 -X PUT -H "$JA" -d '{"x":"1"}' "$B/act/priv/1"
  body "[$m] GET priv/1 public-read shows x"    '"x"' -X GET "$B/act/priv/1"
  code "[$m] set \$policy read=nobody -> 204"   204 -X PUT -H "$JA" -d '{"$policy":{"read":["sub:nobody"]}}' "$B/act/priv/1"
  code "[$m] GET priv/1 read-denied -> 404"     404 -X GET "$B/act/priv/1"
  nbody "[$m] read-denied object hidden from GET /act" 'priv/1' -X GET "$B/act"
  code "[$m] reopen \$policy read=public -> 204" 204 -X PUT -H "$JA" -d '{"$policy":{"read":["public"]}}' "$B/act/priv/1"
  nbody "[$m] \$policy never in representation"  '$policy' -X GET "$B/act/priv/1"
  code "[$m] malformed \$policy -> 400"         400 -X PUT -H "$JA" -d '{"$policy":{"read":["nope:x"]}}' "$B/act/priv/1"
  code "[$m] PUT wg/1 -> 201"                   201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/wg/1"
  code "[$m] lock write=nobody -> 204"          204 -X PUT -H "$JA" -d '{"$policy":{"read":["public"],"write":["sub:nobody"]}}' "$B/act/wg/1"
  code "[$m] undeclared write now 403"          403 -X PUT -H "$JA" -d '{"b":"2"}' "$B/act/wg/1"
  code "[$m] PUT dg/1 -> 201"                   201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/dg/1"
  code "[$m] lock delete=nobody -> 204"         204 -X PUT -H "$JA" -d '{"$policy":{"read":["public"],"delete":["sub:nobody"]}}' "$B/act/dg/1"
  code "[$m] DELETE dg/1 denied -> 403"         403 -X DELETE "$B/act/dg/1"

  say "[$m] Object policy read-back (?meta=policy, feature object-policy-read)"
  # Anonymous owns the objects it creates, so it is the manager and may read the
  # policy; the read renders the EFFECTIVE policy (defaults filled) + $owner.
  code "[$m] PUT pol/1 -> 201"                   201 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/pol/1"
  body "[$m] owner reads default policy"         '"write":["owner"]' -X GET "$B/act/pol/1?meta=policy"
  body "[$m] policy read echoes \$owner"         '"owner":"anonymous"' -X GET "$B/act/pol/1?meta=policy"
  body "[$m] policy read NOT in representation: facet only" '"delete"' -X GET "$B/act/pol/1?meta=policy"
  code "[$m] set \$policy w/ delegate -> 204"    204 -X PUT -H "$JA" -d '{"$policy":{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}}' "$B/act/pol/1"
  body "[$m] policy read-back round-trips delegate" 'sub:bob' -X GET "$B/act/pol/1?meta=policy"
  nbody "[$m] plain GET still omits \$policy"    '$policy' -X GET "$B/act/pol/1"
  code "[$m] unknown ?meta facet -> 400"         400 -X GET "$B/act/pol/1?meta=bogus"
  code "[$m] ?meta=policy on missing obj -> 404" 404 -X GET "$B/act/pol/absent?meta=policy"
  code "[$m] lock write=nobody -> 204"           204 -X PUT -H "$JA" -d '{"$policy":{"read":["public"],"write":["sub:nobody"]}}' "$B/act/pol/1"
  # The owner holds manage whatever its write list says (restact draft: `$policy` is the owner's alone).
  code "[$m] owner outside its own write list still reads the policy" 200 -X GET "$B/act/pol/1?meta=policy"
  body "[$m] but public read of body still works" '"a"' -X GET "$B/act/pol/1"

  say "[$m] Raw \$policy read (?meta=policy&raw=1, ADR-0034)"
  code "[$m] PUT raw/1 (read-only \$policy) -> 201" 201 -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["public"]}}' "$B/act/raw/1"
  body "[$m] effective fills write default"       '"write":["owner"]' -X GET "$B/act/raw/1?meta=policy"
  nbody "[$m] raw leaves the unset write list out" '"write"' -X GET "$B/act/raw/1?meta=policy&raw=1"

  say "[$m] Ownership is fixed (\$owner may only restate the owner, ADR-0111)"
  # write=public keeps anonymous a MANAGER (so it can still read the policy). Nobody,
  # the owner included, can change who owns the object; restating the owner is a no-op.
  code "[$m] PUT own/1 (write=public) -> 201"    201 -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["public"],"write":["public"]}}' "$B/act/own/1"
  code "[$m] owner gives \$owner -> bob 403"      403 -X PUT -H "$JA" -d '{"$owner":"bob"}' "$B/act/own/1"
  body "[$m] owner is still anonymous"            '"owner":"anonymous"' -X GET "$B/act/own/1?meta=policy"
  code "[$m] owner restating \$owner -> 204"      204 -X PUT -H "$JA" -d '{"$owner":"anonymous"}' "$B/act/own/1"
  code "[$m] empty \$owner -> 400"                400 -X PUT -H "$JA" -d '{"$owner":""}' "$B/act/own/1"

  say "[$m] Property value inheritance (REST and via a verb)"
  code "[$m] deploy cfg:init (action)"          201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=cfg:init&kind=action&$WALL"
  code "[$m] declare inherit props on cfg"      204 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"theme","inherit":true,"default":"D"},{"name":"lang","inherit":true,"default":"en"}]}' "$B/act/cfg:init/props"
  body "[$m] verb sets theme on cfg -> ok"      "ok"   -X POST --data-binary 'set theme blue' "$B/act/cfg:init"
  # A never-created instance is ABSENT even though `theme`/`lang` would inherit:
  # existence == own stored data; inheritance only ENRICHES an existing object
  # (ADR-0031), consistent with GET /act, a verb's bound `get` and `get-at` (restact#539).
  code "[$m] phantom cfg/1 (no data) -> 404"    404 -X GET "$B/act/cfg/1"
  code "[$m] PUT cfg/1 local data -> 201"       201 -X PUT -H "$JA" -d '{"own":"x"}' "$B/act/cfg/1"
  body "[$m] REST: existing cfg/1 inherits theme" 'blue' -X GET "$B/act/cfg/1"
  body "[$m] REST: existing cfg/1 default lang" 'en'   -X GET "$B/act/cfg/1"
  code "[$m] PUT cfg/2 local theme=red -> 201"  201 -X PUT -H "$JA" -d '{"theme":"red"}' "$B/act/cfg/2"
  body "[$m] REST: local override wins (cfg/2)" 'red'  -X GET "$B/act/cfg/2"
  # Via a verb's object capability: an existing object's inherited value is seeded in the
  # snapshot — under process isolation this happens in the worker, proving backend parity.
  code "[$m] deploy cfg/{id}:probe (action)"    201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=cfg/{id}:probe&kind=action&$WALL"
  code "[$m] declare theme inherit on probe"    204 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"theme","inherit":true,"default":"D"}]}' "$B/act/cfg/{id}:probe/props"
  # Never-created cfg/5 (its child cfg/5/sub is seeded further down; cfg/5 itself stays empty):
  # no inherited value and no declared default on any surface (restact#539).
  body "[$m] VERB: bound get on absent cfg/5 inherits nothing" '<none>' -X POST --data-binary 'get theme' "$B/act/cfg/5:probe"
  body "[$m] VERB: bound get on absent cfg/5 has no default"   '<none>' -X POST --data-binary 'get lang' "$B/act/cfg/5:probe"
  body "[$m] VERB: get-at on absent cfg/6 inherits nothing"    '<none>' -X POST --data-binary 'getat cfg/6 theme' "$B/act/cfg/5:probe"
  body "[$m] VERB: get-at on absent cfg/6 has no default"      '<none>' -X POST --data-binary 'getat cfg/6 lang' "$B/act/cfg/5:probe"
  body "[$m] VERB: bound get on absent cfg/6 inherits nothing" '<none>' -X POST --data-binary 'get theme' "$B/act/cfg/6:probe"
  # The reads above must not have created the objects.
  code "[$m] cfg/6 still absent on the data plane -> 404" 404 -X GET "$B/act/cfg/6"
  # Read-your-writes: the invocation's own buffered set makes cfg/7 exist, so it inherits.
  body "[$m] VERB: after its own set, bound get inherits theme" 'blue' -X POST --data-binary $'multi\nset note x\nget theme' "$B/act/cfg/7:probe"
  body "[$m] VERB: after its own set, bound get has the default lang" 'en' -X POST --data-binary $'multi\nset note y\nget lang' "$B/act/cfg/8:probe"
  body "[$m] REST: committed cfg/7 shows the inherited theme" 'blue' -X GET "$B/act/cfg/7"
  body "[$m] REST: committed cfg/7 holds its own member"      '"note":"x"' -X GET "$B/act/cfg/7"
  body "[$m] VERB: local instance wins"         'red'  -X POST --data-binary 'get theme' "$B/act/cfg/2:probe"
  code "[$m] inherit on shared scope -> 400"    400 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"g","scope":"shared","inherit":true}]}' "$B/act/cfg:init/props"

  say "[$m] An array in place of a declaration or its acl is refused and stores nothing"
  local PU="$B/act/pshape:init/props" bad_body tag before n=0
  local DECL='{"dataProperties":[{"name":"p","acl":{"read":["owner"],"write":["owner"]}}]}'
  code "[$m] deploy pshape:init (action)"       201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=pshape:init&kind=action&$WALL"
  for bad_body in \
    '{"dataProperties":[{"name":"p","acl":[["sub:alice"],["sub:alice"]]}]}' \
    '{"dataProperties":[{"name":"p","acl":[]}]}' \
    '{"dataProperties":[["q","instance",true]]}'; do
    n=$((n+1))
    code "[$m] shape $n: the object form is accepted"  204 -X PUT -H "$JA" -d "$DECL" "$PU"
    tag="$(etag_of "$PU")"; before="$(curl -gs "$PU")"
    case "$tag|$before" in '"'*'|'*'"name":"p"'*) ok "[$m] shape $n: control: declarations and ETag read back";; *) bad "[$m] shape $n: control read: tag '$tag' body '$before'";; esac
    body "[$m] shape $n: refused invalid-input"        'invalid-input' -X PUT -H "$JA" -d "$bad_body" "$PU"
    code "[$m] shape $n: refused 400"                  400 -X PUT -H "$JA" -d "$bad_body" "$PU"
    [ "$(curl -gs "$PU")" = "$before" ] && ok "[$m] shape $n: declarations unchanged" || bad "[$m] shape $n: declarations now '$(curl -gs "$PU")'"
    [ "$(etag_of "$PU")" = "$tag" ] && ok "[$m] shape $n: ETag unchanged" || bad "[$m] shape $n: ETag $tag became '$(etag_of "$PU")'"
  done

  # ADR-0033: object capability shape (properties+children+verbs) + cross-object
  # set-at on BOTH backends — under process isolation these run in the worker,
  # proving backend parity for the new capability methods.
  code "[$m] seed child cfg/5/sub"              201 -X PUT -H "$JA" -d '{"v":"1"}' "$B/act/cfg/5/sub"
  body "[$m] VERB: shape lists a child"         'cfg/5/sub' -X POST --data-binary 'shape' "$B/act/cfg/5:probe"
  body "[$m] VERB: shape lists a verb"          'probe'     -X POST --data-binary 'shape' "$B/act/cfg/5:probe"
  code "[$m] VERB: set-at foreign object 200"   200 -X POST --data-binary 'setat cfgtgt note hi' "$B/act/cfg/5:probe"
  body "[$m] foreign object got set-at value"   'hi' -X GET "$B/act/cfgtgt"

  # restactd#2360: the values one read inherits are bounded together; each holder alone is under the
  # per-object caps.
  say "[$m] Inherited values too large to return together (507 memory-limit)"
  local big="$RUN_DIR/big" n
  for n in x y z; do
    awk -v k="$n" -v len="$([[ $n == y ]] && echo 200000 || echo 400000)" 'BEGIN{printf "{\"%s\":[0",k; for(i=1;i<len;i++)printf ",0"; print "]}"}' >"$big.$n"
  done
  local props='{"dataProperties":[{"name":"x","inherit":true},{"name":"y","inherit":true},{"name":"z","inherit":true}]}'
  code "[$m] deploy big:init (action)"          201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=big:init&kind=action&$WALL"
  code "[$m] declare three inherit props on big" 204 -X PUT -H "$JA" -d "$props" "$B/act/big:init/props"
  code "[$m] deploy the leaf's bound verb"      201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=big/{id}/{id}/{id}/{id}:probe&kind=action&$WALL"
  code "[$m] declare the props on it"           204 -X PUT -H "$JA" -d "$props" "$B/act/big/{id}/{id}/{id}/{id}:probe/props"
  code "[$m] first holder -> 201"               201 -X PUT -H "$JA" --data-binary @"$big.x" "$B/act/big/a"
  code "[$m] second holder -> 201"              201 -X PUT -H "$JA" --data-binary @"$big.y" "$B/act/big/a/b"
  code "[$m] the leaf -> 201"                   201 -X PUT -H "$JA" -d '{"own":"o"}' "$B/act/big/a/b/c/leaf"
  code "[$m] two inherited values fit"          200 -X GET "$B/act/big/a/b/c/leaf"
  code "[$m] third holder -> 201"               201 -X PUT -H "$JA" --data-binary @"$big.z" "$B/act/big/a/b/c"
  code "[$m] GET past the bound -> 507"         507 -X GET "$B/act/big/a/b/c/leaf"
  body "[$m] with code memory-limit"            '"restact_code":"memory-limit"' -X GET "$B/act/big/a/b/c/leaf"
  body "[$m] and the fixed detail"              'the values this object inherits are too large to return together' -X GET "$B/act/big/a/b/c/leaf"
  nbody "[$m] and no Retry-After"               'etry-' -D - -o /dev/null -X GET "$B/act/big/a/b/c/leaf"
  code "[$m] HEAD past the bound -> 507"        507 -I "$B/act/big/a/b/c/leaf"
  code "[$m] a conditional PUT -> 507"          507 -X PUT -H "$JA" -H 'If-Match: *' -d '{"own":"changed"}' "$B/act/big/a/b/c/leaf"
  code "[$m] the bound verb still runs"         200 -X POST --data-binary 'setat bigmark ran yes' "$B/act/big/a/b/c/leaf:probe"
  body "[$m] and its write landed"              '"ran":"yes"' -X GET "$B/act/bigmark"
  body "[$m] and reads an inherited value"      '[0,0,0' -X POST --data-binary 'get z' "$B/act/big/a/b/c/leaf:probe"
  code "[$m] the owner sets the property"       204 -X PUT -H "$JA" -d '{"z":"own"}' "$B/act/big/a/b/c/leaf"
  body "[$m] and reads the object again"        '"own":"o"' -X GET "$B/act/big/a/b/c/leaf"

  say "[$m] Accessor-verb dispatch (on by default)"
  code "[$m] GET acc/1 no accessor/no data 404" 404 -X GET "$B/act/acc/1"
  code "[$m] POST acc/1 no create accessor 405" 405 -X POST -d 'x' "$B/act/acc/1"
  code "[$m] deploy acc/{id}:get (function)"    201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=acc/{id}:get&kind=function&$WALL"
  body "[$m] GET acc/1 dispatches to :get"      '3' -X GET "$B/act/acc/1?input=a%20b%20c"
  # An accessor `:get` dispatched for an absent object sees the same absence (restact#539).
  code "[$m] deploy ag:init (action)"           201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ag:init&kind=action&$WALL"
  code "[$m] declare theme inherit on ag:init"  204 -X PUT -H "$JA" -d '{"dataProperties":[{"name":"theme","inherit":true,"default":"D"}]}' "$B/act/ag:init/props"
  body "[$m] verb sets theme on the ag holder"  "ok" -X POST --data-binary 'set theme green' "$B/act/ag:init"
  code "[$m] deploy ag/{id}:get (function)"     201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ag/{id}:get&kind=function&$WALL"
  code "[$m] declare theme inherit on ag :get"  204 -X PUT -H "$JA" -H 'Content-Type: application/json' -d '{"dataProperties":[{"name":"theme","inherit":true,"default":"D"}]}' "$B/act/ag/{id}:get/props"
  code "[$m] PUT ag/10 local data -> 201"       201 -X PUT -H "$JA" -d '{"own":"x"}' "$B/act/ag/10"
  body "[$m] :get accessor on existing ag/10 inherits theme" 'green' -X GET "$B/act/ag/10?input=get%20theme"
  body "[$m] :get accessor on absent ag/9 sees nothing inherited" '<none>' -X GET "$B/act/ag/9?input=get%20theme"
  code "[$m] deploy acc/{id}:create (action)"   201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=acc/{id}:create&kind=action&$WALL"
  body "[$m] POST acc/1 dispatches to :create"  'ok' -X POST --data-binary 'set k v' "$B/act/acc/1"
  hdr  "[$m] OPTIONS acc/1 Allow has POST"      'POST' -X OPTIONS "$B/act/acc/1"
  # :list (collection enumeration) on GET, :set (partial/property write) on PATCH,
  # and PATCH's back-compat fall-through to :update (ADR-0037).
  code "[$m] deploy lst/{id}:list (function)"   201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=lst/{id}:list&kind=function&$WALL"
  body "[$m] GET lst/1 dispatches to :list"     '3' -X GET "$B/act/lst/1?input=a%20b%20c"
  code "[$m] deploy st/{id}:set (action)"       201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=st/{id}:set&kind=action&$WALL"
  body "[$m] PATCH st/1 dispatches to :set"     'ok' -X PATCH --data-binary 'set k v' "$B/act/st/1"
  hdr  "[$m] OPTIONS st/1 Allow has PATCH"      'PATCH' -X OPTIONS "$B/act/st/1"
  code "[$m] deploy up/{id}:update (action)"    201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=up/{id}:update&kind=action&$WALL"
  body "[$m] PATCH up/1 falls back to :update"  'ok' -X PATCH --data-binary 'set k v' "$B/act/up/1"
  say "[$m] A bare object path names HEAD in Allow"
  allow_is "[$m] no accessor" 'GET, HEAD, PUT, DELETE, OPTIONS' plain/1 POST PATCH
  allow_is "[$m] :create adds POST" 'GET, HEAD, POST, PUT, DELETE, OPTIONS' acc/1 PATCH
  allow_is "[$m] :set adds PATCH" 'GET, HEAD, PUT, PATCH, DELETE, OPTIONS' st/1 POST
  allow_is "[$m] :update adds PATCH" 'GET, HEAD, PUT, PATCH, DELETE, OPTIONS' up/1 POST
  code "[$m] deploy x:list as action -> 400"    400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=x:list&kind=action&$WALL"
  code "[$m] deploy x:set as function -> 400"   400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=x:set&kind=function&$WALL"
  code "[$m] deploy x:get as action -> 400"     400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=x:get&kind=action&$WALL"
  code "[$m] deploy x:create as function -> 400" 400 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=x:create&kind=function&$WALL"
  # The accessor's execute policy OVERRIDES the baseline object read gate.
  code "[$m] PUT ovr/1 -> 201"                  201 -X PUT -H "$JA" -d '{"x":"1"}' "$B/act/ovr/1"
  code "[$m] ovr/1 \$policy read=nobody -> 204" 204 -X PUT -H "$JA" -d '{"$policy":{"read":["sub:nobody"]}}' "$B/act/ovr/1"
  code "[$m] GET ovr/1 stored read gated 404"   404 -X GET "$B/act/ovr/1"
  code "[$m] deploy ovr/{id}:get (function)"    201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=ovr/{id}:get&kind=function&$WALL"
  body "[$m] GET ovr/1 accessor overrides gate" '2' -X GET "$B/act/ovr/1?input=a%20b"

  say "[$m] Discovery advertises the features"
  body "[$m] object-policy"        '"object-policy"' -X GET "$B/.well-known/restact"
  body "[$m] property-inheritance" '"property-inheritance"' -X GET "$B/.well-known/restact"
  body "[$m] bare-path-accessor"   '"bare-path-accessor-dispatch"' -X GET "$B/.well-known/restact"
  body "[$m] set-list-accessors"   '"set-list-accessors"' -X GET "$B/.well-known/restact"
  body "[$m] accessorDispatch flag" '"accessorDispatch":true' -X GET "$B/.well-known/restact"
}

say "Build host + guests"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
build_guest component obj-probe || { echo "obj-probe build failed"; exit 2; }
build_guest component word-count || { echo "word-count build failed"; exit 2; }

say "Backend: in-process"
start_host && suite "in-process"
start_host && suite_query_names "in-process"
start_host && suite_overlap "in-process"

say "Backend: process isolation (ADR-0019)"
start_host RESTACT_ISOLATION=process && suite "process"
start_host RESTACT_ISOLATION=process && suite_query_names "process"
start_host RESTACT_ISOLATION=process && suite_overlap "process"

for binding in implicit strict; do
  start_host RESTACT_JWT_SECRET="$JWT_KEY" RESTACT_OBJECT_BINDING="$binding" && suite_addup "in-process/$binding"
  start_host RESTACT_JWT_SECRET="$JWT_KEY" RESTACT_OBJECT_BINDING="$binding" RESTACT_ISOLATION=process && suite_addup "process/$binding"
done


# suite_precond <label> — restact#576 / restact#659: a precondition the host can't evaluate honestly
# is refused, never ignored. An accessor-dispatched write carrying If-Match / If-None-Match is
# 400 and the accessor never runs (the `ran` marker stays absent); a verb-route ACTION likewise;
# :get and a verb-route FUNCTION evaluate both headers against their output ETag; the plain
# data-plane path (no accessor) keeps its 412 / 204.
JSR=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
JSH='Content-Type: text/javascript'
RAN='function invoke(i){ obj.set("ran","1"); return "ok"; }'
STABLE='function invoke(i){ return "stable-output"; }'
etag_of() { curl -gs -o /dev/null -D - "$@" | tr -d '\r' | sed -n 's/^[Ee][Tt][Aa][Gg]: *//p'; }
# ran_absent <desc> <url>: the object is readable (so this is not vacuous) and holds no `ran`.
ran_absent() { local d="$1" u="$2"; code "$d (object readable)" 200 "$u"; nbody "$d (accessor never ran)" '"ran"' "$u"; }
ran_present() { body "$1" '"ran"' "$2"; }

suite_precond() {
  local m="$1"
  say "[$m] Preconditions are refused or evaluated, never ignored (restact#576, restact#659)"
  if [ ! -f "$JSR" ]; then
    # RESTACT_REQUIRE_JS=1 (CI) turns a missing runner into a failure, not a skip.
    if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then bad "[$m] JS runner missing ($JSR) but RESTACT_REQUIRE_JS=1: build it with scripts/build-js-runner.sh"
    else say "[$m] skip: JS runner not built ($JSR)"; fi
    return
  fi
  local i
  for i in c1 c2 c3 c4 c5 c6 c7 ok_put; do
    code "[$m] seed pc/$i" 201 -X PUT -H "$JA" -d '{"v":"0"}' "$B/act/pc/$i"
  done
  code "[$m] seed pg/rd1" 201 -X PUT -H "$JA" -d '{"v":"0"}' "$B/act/pg/rd1"
  local TAG; TAG="$(etag_of "$B/act/pc/c1")"
  [ -n "$TAG" ] && ok "[$m] seed ETag read ($TAG)" || bad "[$m] no ETag on pc/c1"
  for a in update set create delete; do
    code "[$m] deploy pc/{id}:$a (JS action)" 201 -X POST -H "$JSH" --data-binary "$RAN" "$B/act/modules?verb=pc/{id}:$a&kind=action&exec=public&lang=text/javascript&$WALL"
  done
  code "[$m] deploy pg/{id}:get (JS function)" 201 -X POST -H "$JSH" --data-binary "$STABLE" "$B/act/modules?verb=pg/{id}:get&kind=function&exec=public&lang=text/javascript&$WALL"

  # Control: the same writes without a header reach the accessor.
  code "[$m] PUT pc/ok_put no header -> accessor runs" 200 -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/pc/ok_put"

  # Accessor-served writes carrying a precondition: 400 invalid-input, accessor never ran.
  code  "[$m] PUT If-Match current tag -> 400"      400 -X PUT -H "$JA" -H "If-Match: $TAG" -d '{"a":"1"}' "$B/act/pc/c1"
  body  "[$m] 400 is invalid-input"                 'invalid-input' -X PUT -H "$JA" -H "If-Match: $TAG" -d '{"a":"1"}' "$B/act/pc/c1"
  code  "[$m] PUT If-Match stale -> 400"            400 -X PUT -H "$JA" -H 'If-Match: "nope"' -d '{"a":"1"}' "$B/act/pc/c2"
  code  "[$m] PUT If-Match malformed -> 400"        400 -X PUT -H "$JA" -H 'If-Match: abc' -d '{"a":"1"}' "$B/act/pc/c3"
  code  "[$m] PUT If-None-Match * -> 400"           400 -X PUT -H "$JA" -H 'If-None-Match: *' -d '{"a":"1"}' "$B/act/pc/c4"
  code  "[$m] PATCH (:set) If-Match -> 400"         400 -X PATCH -H "$JA" -H 'If-Match: "nope"' -d '{"a":"1"}' "$B/act/pc/c5"
  code  "[$m] POST (:create) If-None-Match * -> 400" 400 -X POST -H "$JA" -H 'If-None-Match: *' -d '{"a":"1"}' "$B/act/pc/c6"
  code  "[$m] DELETE (:delete) If-Match -> 400"     400 -X DELETE -H 'If-Match: "nope"' "$B/act/pc/c7"
  for i in c1 c2 c3 c4 c5 c6 c7; do ran_absent "[$m] pc/$i" "$B/act/pc/$i"; done
  ran_present "[$m] control: the headerless PUT ran the accessor" "$B/act/pc/ok_put"

  # :get evaluates both headers against the output ETag.
  local GT; GT="$(etag_of "$B/act/pg/rd1")"
  case "$GT" in 'W/"'*) ok "[$m] :get output ETag is weak ($GT)";; *) bad "[$m] :get output ETag is not weak: '$GT'";; esac
  code "[$m] :get If-Match stale -> 412"            412 "$B/act/pg/rd1" -H 'If-Match: "nope"'
  code "[$m] :get If-Match current -> 412"          412 "$B/act/pg/rd1" -H "If-Match: $GT"
  code "[$m] :get If-Match strong form -> 412"      412 "$B/act/pg/rd1" -H "If-Match: ${GT#W/}"
  code "[$m] :get If-Match * -> 200"                200 "$B/act/pg/rd1" -H 'If-Match: *'
  code "[$m] :get If-None-Match exact -> 304"       304 "$B/act/pg/rd1" -H "If-None-Match: $GT"
  code "[$m] :get If-None-Match strong form -> 304" 304 "$B/act/pg/rd1" -H "If-None-Match: ${GT#W/}"
  code "[$m] :get If-None-Match list -> 304"        304 "$B/act/pg/rd1" -H "If-None-Match: \"other\", $GT"
  code "[$m] :get If-Match malformed -> 400"        400 "$B/act/pg/rd1" -H 'If-Match: abc'
  code "[$m] :get If-None-Match malformed -> 400"   400 "$B/act/pg/rd1" -H 'If-None-Match: abc'
  code "[$m] ?meta=policy If-Match \"x\" -> 412"    412 "$B/act/pg/rd1?meta=policy" -H 'If-Match: "x"'
  code "[$m] ?meta=policy If-Match malformed -> 400" 400 "$B/act/pg/rd1?meta=policy" -H 'If-Match: abc'
  # SSE: -m 2 bounds a stream that (wrongly) opens; the status is read from the first line.
  code "[$m] SSE subscribe + If-None-Match -> 400"  400 -m 2 -H 'Accept: text/event-stream' -H 'If-None-Match: *' "$B/act/pc/c1"

  # Verb routes (#659): an action with a precondition is refused; a function evaluates them.
  code "[$m] deploy pcv/{id}:act (JS action)" 201 -X POST -H "$JSH" --data-binary "$RAN" "$B/act/modules?verb=pcv/{id}:act&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$m] deploy pcv/{id}:fn (JS function)" 201 -X POST -H "$JSH" --data-binary "$STABLE" "$B/act/modules?verb=pcv/{id}:fn&kind=function&exec=public&lang=text/javascript&$WALL"
  for i in va1 va2 va3 va_ok vf1; do code "[$m] seed pcv/$i" 201 -X PUT -H "$JA" -d '{"v":"0"}' "$B/act/pcv/$i"; done
  code "[$m] action POST control (no header) -> 200" 200 -X POST -d x "$B/act/pcv/va_ok:act"
  ran_present "[$m] control: the action ran" "$B/act/pcv/va_ok"
  code "[$m] action + If-Match stale -> 400"        400 -X POST -H 'If-Match: "nope"' -d x "$B/act/pcv/va1:act"
  code "[$m] action + If-None-Match * -> 400"       400 -X POST -H 'If-None-Match: *' -d x "$B/act/pcv/va2:act"
  code "[$m] action + If-Match malformed -> 400"    400 -X POST -H 'If-Match: abc' -d x "$B/act/pcv/va3:act"
  for i in va1 va2 va3; do ran_absent "[$m] pcv/$i" "$B/act/pcv/$i"; done
  local FT; FT="$(etag_of "$B/act/pcv/vf1:fn")"
  case "$FT" in 'W/"'*) ok "[$m] function output ETag is weak ($FT)";; *) bad "[$m] function output ETag is not weak: '$FT'";; esac
  code "[$m] fn If-None-Match exact -> 304"         304 "$B/act/pcv/vf1:fn" -H "If-None-Match: $FT"
  code "[$m] fn If-Match current -> 412"            412 "$B/act/pcv/vf1:fn" -H "If-Match: $FT"
  code "[$m] fn If-Match strong form -> 412"        412 "$B/act/pcv/vf1:fn" -H "If-Match: ${FT#W/}"
  code "[$m] fn If-Match * -> 200"                  200 "$B/act/pcv/vf1:fn" -H 'If-Match: *'
  code "[$m] fn If-None-Match strong form -> 304"   304 "$B/act/pcv/vf1:fn" -H "If-None-Match: ${FT#W/}"
  code "[$m] fn If-Match stale -> 412"              412 "$B/act/pcv/vf1:fn" -H 'If-Match: "nope"'
  code "[$m] fn If-Match malformed -> 400"          400 "$B/act/pcv/vf1:fn" -H 'If-Match: abc'
  code "[$m] fn If-None-Match malformed -> 400"     400 "$B/act/pcv/vf1:fn" -H 'If-None-Match: abc'

  # Unchanged: the plain data-plane path (no accessor on `plain`).
  local PT
  code "[$m] seed plain/p1" 201 -X PUT -H "$JA" -d '{"v":"0"}' "$B/act/plain/p1"
  PT="$(etag_of "$B/act/plain/p1")"
  code "[$m] plain PUT stale tag -> 412"            412 -X PUT -H "$JA" -H 'If-Match: "stale"' -d '{"a":"1"}' "$B/act/plain/p1"
  code "[$m] plain PUT If-None-Match * existing -> 412" 412 -X PUT -H "$JA" -H 'If-None-Match: *' -d '{"a":"1"}' "$B/act/plain/p1"
  code "[$m] plain PUT current tag -> 204"          204 -X PUT -H "$JA" -H "If-Match: $PT" -d '{"a":"1"}' "$B/act/plain/p1"
}

# suite_inherit_auth <label> — restact#407 (ADR-0112 A1): an inherited value is gated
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
  local PROPS='{"dataProperties":[{"name":"sec","inherit":true,"acl":{"read":["owner"],"write":["owner"]}},{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}},{"name":"pv","inherit":true,"acl":{"read":["prop:reader"],"write":["owner"]}}]}'

  say "[$m] Inherited values are gated at the holder (restact#407)"
  code "[$m] alice PUT ih (the holder)"            201 "${A[@]}" -X PUT -H "$JA" -d '{"note":"root","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/ih"
  code "[$m] alice deploys ih:decl"                201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ih:decl&kind=action&exec=public&$WALL"
  code "[$m] alice declares the three members"     204 "${A[@]}" -X PUT -H "$JA" -d "$PROPS" "$B/act/ih:decl/props"
  code "[$m] alice stores the holder values"       204 "${A[@]}" -X PUT -H "$JA" -d '{"sec":"S3CRET","pub":"OPEN","reader":"alice","pv":"PVSECRET"}' "$B/act/ih"
  code "[$m] alice deploys ih/{id}:probe"          201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ih/{id}:probe&kind=action&exec=public&$WALL"
  code "[$m] alice declares the probe's members"   204 "${A[@]}" -X PUT -H "$JA" -d "$PROPS" "$B/act/ih/{id}:probe/props"

  # A bound get on a child the verb itself creates first (an absent child inherits nothing):
  # bob is only its creator.
  nbody "[$m] bob: bound get sec on ih/7 hides the holder's value" 'S3CRET' "${BOB[@]}" -X POST --data $'multi\nset note x\nget sec\nget pub' "$B/act/ih/7:probe"
  body  "[$m] bob: bound get pub on ih/7 (vacuity: same probe sees pub)" 'OPEN' "${BOB[@]}" -X POST --data $'multi\nset note y\nget sec\nget pub' "$B/act/ih/7:probe"
  body  "[$m] alice: bound get sec on ih/13"              'S3CRET' "${A[@]}"   -X POST --data $'multi\nset note z\nget sec' "$B/act/ih/13:probe"

  # A child bob owns: the data plane and get-at/shape-at must not unlock the holder either.
  code  "[$m] bob PUT ih/8 (his own child)"              201 "${BOB[@]}" -X PUT -H "$JA" -d '{"x":"1","reader":"bob","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/ih/8"
  nbody "[$m] bob GET ih/8 hides sec"                    'S3CRET'   "${BOB[@]}" "$B/act/ih/8"
  nbody "[$m] bob GET ih/8 hides pv (prop:reader names alice on ih)" 'PVSECRET' "${BOB[@]}" "$B/act/ih/8"
  body  "[$m] bob GET ih/8 shows pub (vacuity)"          'OPEN'     "${BOB[@]}" "$B/act/ih/8"
  body  "[$m] alice GET ih/8 shows sec (bounded by her read of ih)" 'S3CRET' "${A[@]}" "$B/act/ih/8"
  nbody "[$m] bob: getat ih/8 sec"                       'S3CRET' "${BOB[@]}" -X POST --data 'getat ih/8 sec' "$B/act/ih/7:probe"
  lacks_prop "[$m] bob: shapeat ih/8 omits sec"          sec "${BOB[@]}" -X POST --data 'shapeat ih/8' "$B/act/ih/7:probe"
  has_prop   "[$m] bob: shapeat ih/8 lists pub (vacuity)" pub "${BOB[@]}" -X POST --data 'shapeat ih/8' "$B/act/ih/7:probe"

  # An attacker-chosen declaration on bob's own child.
  code  "[$m] bob deploys ih/8:steal"                   201 "${BOB[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ih/8:steal&kind=action&exec=public&$WALL"
  code  "[$m] bob's sec declaration over alice's is refused" 409 "${BOB[@]}" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"sec","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]}' "$B/act/ih/8:steal/props"
  code  "[$m] bob: steal verb call succeeds (vacuity)"  200 "${BOB[@]}" -X POST --data 'get sec' "$B/act/ih/8:steal"
  nbody "[$m] bob: steal verb's bound get sec"           'S3CRET' "${BOB[@]}" -X POST --data 'get sec' "$B/act/ih/8:steal"
  nbody "[$m] bob GET ih/8 still hides sec"              'S3CRET' "${BOB[@]}" "$B/act/ih/8"
  # One level down the declaration is accepted, and the holder's ACL still gates the value.
  code  "[$m] bob PUT ih/8/c (his own grandchild)"       201 "${BOB[@]}" -X PUT -H "$JA" -d '{"x":"1"}' "$B/act/ih/8/c"
  code  "[$m] bob deploys ih/8/c:near"                  201 "${BOB[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ih/8/c:near&kind=action&exec=public&$WALL"
  code  "[$m] bob declares sec read:[public] on ih/8/c"  204 "${BOB[@]}" -X PUT -H "$JA" -d '{"dataProperties":[{"name":"sec","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]}' "$B/act/ih/8/c:near/props"
  code  "[$m] bob: ih/8/c:near call succeeds (vacuity)" 200 "${BOB[@]}" -X POST --data 'get sec' "$B/act/ih/8/c:near"
  nbody "[$m] bob: ih/8/c:near's bound get sec"         'S3CRET' "${BOB[@]}" -X POST --data 'get sec' "$B/act/ih/8/c:near"

  # Write-then-read: a member the verb writes is the child's own.
  body  "[$m] bob: set sec on ih/9"                      'ok'   "${BOB[@]}" -X POST --data 'set sec mine' "$B/act/ih/9:probe"
  body  "[$m] bob: get sec on ih/9 reads his own value"  'mine' "${BOB[@]}" -X POST --data 'get sec' "$B/act/ih/9:probe"
}

# suite_lent_reads <label>: a frame on lent authority reads an inherited value afresh, here after a
# composed child's write; a verb that runs as its caller keeps what its first get returned.
suite_lent_reads() {
  local m="$1"
  local A=(-H "Authorization: Bearer $(mint alice)")
  local BOB=(-H "Authorization: Bearer $(mint bob)")
  local PROPS='{"dataProperties":[{"name":"q","inherit":true}]}'
  local TWICE=$'multi\nget q\ncall ln/1:child setat ln q new\nget q'
  local DEP="kind=action&exec=public&$WALL"

  say "[$m] Inherited values on lent authority are read afresh"
  code "[$m] alice PUT ln (the holder)"           201 "${A[@]}" -X PUT -H "$JA" -d '{"q":"old"}' "$B/act/ln"
  code "[$m] alice deploys ln:decl"               201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ln:decl&$DEP"
  code "[$m] alice declares q inherit"            204 "${A[@]}" -X PUT -H "$JA" -d "$PROPS" "$B/act/ln:decl/props"
  code "[$m] alice PUT the leaf ln/1"             201 "${A[@]}" -X PUT -H "$JA" -d '{"own":"x"}' "$B/act/ln/1"
  code "[$m] alice deploys the composed child"    201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ln/1:child&$DEP"
  code "[$m] alice deploys ln/1:lent"             201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ln/1:lent&$DEP&runs_as=owner&calls=ln/1:child"
  code "[$m] alice deploys ln/1:plain"            201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$OP" "$B/act/modules?verb=ln/1:plain&$DEP&calls=ln/1:child"
  body "[$m] runs_as=owner: the second get reads the child's write" $'old\nok\nnew' "${BOB[@]}" -X POST --data "$TWICE" "$B/act/ln/1:lent"
  body "[$m] and the write is stored"             '"q":"new"' "${A[@]}" "$B/act/ln"
  code "[$m] alice restores q"                    204 "${A[@]}" -X PUT -H "$JA" -d '{"q":"old"}' "$B/act/ln"
  body "[$m] runs as caller: the second get answers as the first" $'old\nok\nold' "${A[@]}" -X POST --data "$TWICE" "$B/act/ln/1:plain"
  body "[$m] though its child's write is stored"  '"q":"new"' "${A[@]}" "$B/act/ln"
  # The same when the verb itself declares the property, which a verb that runs as its caller loads up front.
  code "[$m] alice restores q again"              204 "${A[@]}" -X PUT -H "$JA" -d '{"q":"old"}' "$B/act/ln"
  code "[$m] alice declares q on ln/1:lent"       204 "${A[@]}" -X PUT -H "$JA" -d "$PROPS" "$B/act/ln/1:lent/props"
  body "[$m] runs_as=owner, declaring q: the second get reads the child's write" $'old\nok\nnew' "${BOB[@]}" -X POST --data "$TWICE" "$B/act/ln/1:lent"
}

# suite_manage_inherit <label>: under a marked anchor the `?meta=policy` read-back follows the
# `$policy` set: the anchor's owner reads a child's policy, with or without a `$policy` of the
# child's own, and the child's owner (bob, who created it) never does.
suite_manage_inherit() {
  local m="$1"
  local A=(-H "Authorization: Bearer $(mint alice)") BOB=(-H "Authorization: Bearer $(mint bob)")
  local OPENP='{"read":["public"],"write":["public"],"delete":["owner"]}'
  say "[$m] the policy read-back follows the set under an anchor"
  code  "[$m] alice creates the anchor mi"                     201 "${A[@]}" -X PUT -H "$JA" -d "{\"\$policy\":{\"inherit\":true,\"read\":[\"public\"],\"write\":[\"public\"],\"delete\":[\"owner\"]}}" "$B/act/mi"
  code  "[$m] bob creates mi/c"                               201 "${BOB[@]}" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/mi/c"
  code  "[$m] the anchor's owner reads the inherited policy"   200 "${A[@]}" "$B/act/mi/c?meta=policy"
  code  "[$m] the child's owner does not"                      404 "${BOB[@]}" "$B/act/mi/c?meta=policy"
  code  "[$m] alice sets the child's own policy"               204 "${A[@]}" -X PUT -H "$JA" -d "{\"\$policy\":$OPENP}" "$B/act/mi/c"
  code  "[$m] the anchor's owner reads it (effective)"         200 "${A[@]}" "$B/act/mi/c?meta=policy"
  code  "[$m] the anchor's owner reads it (raw)"               200 "${A[@]}" "$B/act/mi/c?meta=policy&raw=1"
  code  "[$m] the child's owner does not (effective)"          404 "${BOB[@]}" "$B/act/mi/c?meta=policy"
  code  "[$m] the child's owner does not (raw)"                404 "${BOB[@]}" "$B/act/mi/c?meta=policy&raw=1"
}

# suite_manage <label>: `$policy` is the object's owner's alone (the `manage` action) and a
# writer who may not read gets no entity tag. alice owns, bob may write and not read (a drop
# box), carol may read and not write. Every negative cell has a control on the same path.
no_etag() { local d="$1"; shift; local t; t="$(curl -gs -o /dev/null -D - "$@" | tr -d '\r' | sed -n 's/^[Ee][Tt]ag: //p')"; [ -z "$t" ] && ok "$d" || bad "$d — an ETag was sent: $t"; }
suite_manage() {
  local m="$1"
  local A=(-H "Authorization: Bearer $(mint alice)") BOB=(-H "Authorization: Bearer $(mint bob)") CAROL=(-H "Authorization: Bearer $(mint carol)")
  local DROP='{"read":["owner"],"write":["public"],"delete":["public"]}'
  local OPENP='{"read":["public"],"write":["public"],"delete":["owner"]}'
  local GRAB='{"read":["public"],"write":["public"],"delete":["public"]}'

  say "[$m] \$policy is the owner's alone (manage)"
  code  "[$m] alice creates the drop box mg/1"               201 "${A[@]}" -X PUT -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$DROP}" "$B/act/mg/1"
  code  "[$m] control: bob cannot read it"                    404 "${BOB[@]}" "$B/act/mg/1"
  code  "[$m] control: bob's ordinary write is admitted"       204 "${BOB[@]}" -X PUT -H "$JA" -d '{"k":"bob"}' "$B/act/mg/1"
  code  "[$m] bob's \$policy write on the drop box is 404"     404 "${BOB[@]}" -X PUT -H "$JA" -d "{\"\$policy\":$GRAB}" "$B/act/mg/1"
  code  "[$m] bob's mixed write is 404 too"                   404 "${BOB[@]}" -X PUT -H "$JA" -d "{\"k\":\"x\",\"\$policy\":$GRAB}" "$B/act/mg/1"
  code  "[$m] bob's \$policy null is 404"                     404 "${BOB[@]}" -X PUT -H "$JA" -d '{"$policy":null}' "$B/act/mg/1"
  code  "[$m] bob still cannot read it"                       404 "${BOB[@]}" "$B/act/mg/1"
  body  "[$m] and the refused mixed write stored nothing"     '"k":"bob"' "${A[@]}" "$B/act/mg/1"
  code  "[$m] control: the owner's policy write lands"         204 "${A[@]}" -X PUT -H "$JA" -d "{\"\$policy\":$DROP}" "$B/act/mg/1"

  code  "[$m] alice creates the readable mg/2"                201 "${A[@]}" -X PUT -H "$JA" -d "{\"k\":\"v\",\"\$policy\":$OPENP}" "$B/act/mg/2"
  code  "[$m] control: bob reads it"                          200 "${BOB[@]}" "$B/act/mg/2"
  code  "[$m] bob's \$policy write on a readable object is 403" 403 "${BOB[@]}" -X PUT -H "$JA" -d "{\"\$policy\":$GRAB}" "$B/act/mg/2"
  code  "[$m] bob's mixed write is 403 too"                   403 "${BOB[@]}" -X PUT -H "$JA" -d "{\"k\":\"x\",\"\$policy\":$GRAB}" "$B/act/mg/2"
  body  "[$m] nothing of it was stored"                       '"k":"v"' "${A[@]}" "$B/act/mg/2"
  code  "[$m] control: bob's ordinary write is admitted"       204 "${BOB[@]}" -X PUT -H "$JA" -d '{"k":"bob"}' "$B/act/mg/2"

  say "[$m] ?meta=policy answers the owner and no one else"
  for o in mg/1 mg/2; do
    code "[$m] control: the owner reads $o policy"            200 "${A[@]}" "$B/act/$o?meta=policy"
    code "[$m] control: the owner reads $o raw policy"        200 "${A[@]}" "$B/act/$o?meta=policy&raw=1"
    code "[$m] bob (writer) reading $o policy is 404"         404 "${BOB[@]}" "$B/act/$o?meta=policy"
    code "[$m] bob (writer) reading $o raw policy is 404"     404 "${BOB[@]}" "$B/act/$o?meta=policy&raw=1"
    code "[$m] carol reading $o policy is 404"                404 "${CAROL[@]}" "$B/act/$o?meta=policy"
  done

  say "[$m] the owner needs no write grant for \$policy, other members still do"
  code  "[$m] alice creates mg/3 (write: bob only)"           201 "${A[@]}" -X PUT -H "$JA" -d '{"k":"v","$policy":{"read":["public"],"write":["sub:bob"],"delete":["owner"]}}' "$B/act/mg/3"
  code  "[$m] the owner's \$policy-only write lands"           204 "${A[@]}" -X PUT -H "$JA" -d '{"$policy":{"read":["public"],"write":["sub:bob"],"delete":["sub:bob"]}}' "$B/act/mg/3"
  code  "[$m] a member beside it needs write: 403"             403 "${A[@]}" -X PUT -H "$JA" -d "{\"k\":\"alice\",\"\$policy\":$OPENP}" "$B/act/mg/3"
  body  "[$m] and neither was stored"                         '"k":"v"' "${A[@]}" "$B/act/mg/3"
  code  "[$m] control: bob's write grant covers the member"    204 "${BOB[@]}" -X PUT -H "$JA" -d '{"k":"bob"}' "$B/act/mg/3"

  say "[$m] a writer who may not read gets no ETag and no tag comparison"
  local T; T="$(etag_of "${A[@]}" "$B/act/mg/1")"
  [ -n "$T" ] && ok "[$m] control: the owner is sent the tag" || bad "[$m] control: the owner got no tag"
  [ -n "$(etag_of "${CAROL[@]}" "$B/act/mg/2")" ] && ok "[$m] control: a reader is sent the tag" || bad "[$m] control: a reader got no tag"
  no_etag "[$m] bob's GET carries no ETag"                    "${BOB[@]}" "$B/act/mg/1"
  no_etag "[$m] bob's PUT answer carries no ETag"             "${BOB[@]}" -X PUT -H "$JA" -d '{"k":"b1"}' "$B/act/mg/1"
  code  "[$m] bob If-Match the real tag is 412"               412 "${BOB[@]}" -X PUT -H "$JA" -H "If-Match: $T" -d '{"k":"guess"}' "$B/act/mg/1"
  code  "[$m] bob If-Match a wrong tag is 412"                412 "${BOB[@]}" -X PUT -H "$JA" -H 'If-Match: "nope"' -d '{"k":"guess"}' "$B/act/mg/1"
  code  "[$m] bob If-Match * is 412"                          412 "${BOB[@]}" -X PUT -H "$JA" -H 'If-Match: *' -d '{"k":"guess"}' "$B/act/mg/1"
  code  "[$m] bob If-None-Match the real tag proceeds"        204 "${BOB[@]}" -X PUT -H "$JA" -H "If-None-Match: $T" -d '{"k":"b2"}' "$B/act/mg/1"
  code  "[$m] bob If-None-Match * on an existing object is 412" 412 "${BOB[@]}" -X PUT -H "$JA" -H 'If-None-Match: *' -d '{"k":"b3"}' "$B/act/mg/1"
  body  "[$m] none of the refused writes landed"               '"k":"b2"' "${A[@]}" "$B/act/mg/1"
  T="$(etag_of "${A[@]}" "$B/act/mg/1")"
  code  "[$m] control: the owner's real tag matches"          204 "${A[@]}" -X PUT -H "$JA" -H "If-Match: $T" -d '{"k":"a1"}' "$B/act/mg/1"
  code  "[$m] control: the owner's * matches"                 204 "${A[@]}" -X PUT -H "$JA" -H 'If-Match: *' -d '{"k":"a2"}' "$B/act/mg/1"
  T="$(etag_of "${CAROL[@]}" "$B/act/mg/2")"
  code  "[$m] control: a reader-writer's real tag matches"    204 "${BOB[@]}" -X PUT -H "$JA" -H "If-Match: $T" -d '{"k":"b4"}' "$B/act/mg/2"
  T="$(etag_of "${A[@]}" "$B/act/mg/1")"
  code  "[$m] bob DELETE If-Match the real tag is 412"        412 "${BOB[@]}" -X DELETE -H "If-Match: $T" "$B/act/mg/1"
  code  "[$m] bob DELETE If-Match * is 412"                   412 "${BOB[@]}" -X DELETE -H 'If-Match: *' "$B/act/mg/1"
  code  "[$m] the object is still there"                      200 "${A[@]}" "$B/act/mg/1"
  code  "[$m] bob DELETE If-None-Match the real tag proceeds" 204 "${BOB[@]}" -X DELETE -H "If-None-Match: $T" "$B/act/mg/1"
}

if command -v openssl >/dev/null 2>&1; then
  say "Inherited values gated at the holder, in-process (HS256)"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit && suite_inherit_auth "in-process+auth" && suite_lent_reads "in-process+lent"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit && suite_manage "in-process+manage"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_POLICY_INHERITANCE=1 && suite_manage_inherit "in-process+manage-inherit"
  say "Inherited values gated at the holder, process isolation (HS256)"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_ISOLATION=process && suite_inherit_auth "process+auth" && suite_lent_reads "process+lent"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_ISOLATION=process && suite_manage "process+manage"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_POLICY_INHERITANCE=1 RESTACT_ISOLATION=process && suite_manage_inherit "process+manage-inherit"
else
  echo "skip: inherit-gate legs need openssl to mint JWTs"
fi

# ---- accessor read-boundary advisory ----------------------------------------------------
# A get/list accessor's execute policy is not a read boundary; the deploy `201` and the policy
# `204` carry a Restact-Warning header when the accessor admits fewer callers than the object
# read it fronts. The status is asserted on every cell, so a vanished route cannot pass as quiet.
WARN_HDR=restact-warning
WARN_INSTANCE_GET='accessor-read-boundary;verb=get;target=instance'
WARN_OBJECT_GET='accessor-read-boundary;verb=get;target=object'
# call_warn <args...> -> "STATUS=<code>" then the advisory header values, one per line.
call_warn() {
  curl -gs -o /dev/null -D - -w 'STATUS=%{http_code}\n' "$@" | tr -d '\r' \
    | awk -v h="$WARN_HDR" 'BEGIN{IGNORECASE=1} /^STATUS=/ {print; next} { i=index($0,":"); if (i>0 && tolower(substr($0,1,i-1))==h) { v=substr($0,i+1); n=split(v,m,","); for (k=1;k<=n;k++) { sub(/^ +/,"",m[k]); if (index(m[k],"accessor-read-boundary")==1) print "W=" m[k] } } }'
}
# warns <desc> <want-status> <want-warning> <curl args...>
warns() {
  local d="$1" st="$2" want="$3"; shift 3; local out; out="$(call_warn "$@")"
  case "$out" in *"STATUS=$st"*) ;; *) bad "$d — wanted HTTP $st, got: $out"; return;; esac
  [ "$(printf '%s\n' "$out" | grep -c '^W=')" = 1 ] || { bad "$d — wanted exactly one $WARN_HDR, got: $out"; return; }
  case "$out" in *"W=$want"*) ok "$d";; *) bad "$d — wanted $WARN_HDR: $want, got: $out";; esac
}
# nowarn <desc> <want-status> <curl args...>
nowarn() {
  local d="$1" st="$2"; shift 2; local out; out="$(call_warn "$@")"
  case "$out" in *"STATUS=$st"*) ;; *) bad "$d — wanted HTTP $st, got: $out"; return;; esac
  case "$out" in *"W="*) bad "$d — unexpected $WARN_HDR: $out";; *) ok "$d (HTTP $st, no $WARN_HDR)";; esac
}

# suite_advisory <label>: HS256, binding implicit so bob can own an object alice deploys on.
suite_advisory() {
  local m="$1"
  local A=(-H "Authorization: Bearer $(mint alice)")
  local BOB=(-H "Authorization: Bearer $(mint bob)")
  local MOD="$B/act/modules"

  say "[$m] Accessor read-boundary advisory (Restact-Warning)"
  warns  "[$m] born-private get over a default read warns"  201 "$WARN_INSTANCE_GET" "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=adv/{id}:get&kind=function&$WALL"
  nowarn "[$m] exec=public get is quiet"                    201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=advp/{id}:get&kind=function&exec=public&$WALL"
  warns  "[$m] list accessor names its verb"                201 'accessor-read-boundary;verb=list;target=instance' "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=advl/{id}:list&kind=function&$WALL"
  nowarn "[$m] a non-accessor verb name is quiet"           201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=adv/{id}:summarize&kind=function&$WALL"
  nbody  "[$m] the 201 body carries no warning text"        'accessor-read-boundary' "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=advb2/{id}:get&kind=function&$WALL"

  # A concrete route fronting a public object, and one with no policy, which its owner alone reads.
  code   "[$m] alice PUT advc/c3 with no policy"            201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1"}' "$B/act/advc/c3"
  nowarn "[$m] owner-only get over an object with no policy" 201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=advc/c3:get&kind=function&$WALL"
  code   "[$m] alice PUT advc/c1 read=[public]"             201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/advc/c1"
  warns  "[$m] concrete get over a public object warns"     201 "$WARN_OBJECT_GET" "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=advc/c1:get&kind=function&$WALL"
  code   "[$m] alice PUT advc/c2 read=[owner]"              201 "${A[@]}" -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/advc/c2"
  nowarn "[$m] owner-only get over an owner-only read"      201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=advc/c2:get&kind=function&$WALL"

  # The policy write is where an author narrows execute after exec=public.
  nowarn "[$m] deploy adv2 public"                          201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=adv2/{id}:get&kind=function&exec=public&$WALL"
  warns  "[$m] narrowing execute warns on the 204"          204 "$WARN_INSTANCE_GET" "${A[@]}" -X PUT -H "$JA" -d '{"execute":"owner"}' "$B/act/adv2/{id}:get/policy"
  nowarn "[$m] widening execute is quiet"                   204 "${A[@]}" -X PUT -H "$JA" -d '{"execute":"public"}' "$B/act/adv2/{id}:get/policy"

  # A caller who does not manage the object learns nothing; absent and refused look alike.
  code   "[$m] bob PUT bobx/1 (public read)"                201 "${BOB[@]}" -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/bobx/1"
  code   "[$m] bob PUT bobx/2 (public read)"                201 "${BOB[@]}" -X PUT -H "$JA" -d '{"a":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' "$B/act/bobx/2"
  warns  "[$m] the object's owner is warned (control)"      201 "$WARN_OBJECT_GET" "${BOB[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=bobx/2:get&kind=function&$WALL"
  nowarn "[$m] a non-manager gets no advisory"              201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=bobx/1:get&kind=function&$WALL"
  # A code-grantee without verb read learns nothing; with read it is told.
  code   "[$m] bob PUT bobw/1 (read=[sub:carol])"          201 "${BOB[@]}" -X PUT -H "$JA" -d '{"$policy":{"read":["sub:carol"],"write":["owner"],"delete":["owner"]}}' "$B/act/bobw/1"
  nowarn "[$m] alice deploys bobw/1:get (not its manager)"  201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=bobw/1:get&kind=function&$WALL"
  code   "[$m] alice grants bob verb write only"            204 "${A[@]}" -X PUT -H "$JA" -d '{"write":["owner","sub:bob"]}' "$B/act/bobw/1:get/policy"
  code   "[$m] bob cannot read the verb policy (control)"    403 "${BOB[@]}" "$B/act/bobw/1:get/policy"
  nowarn "[$m] bob's redeploy without verb read is quiet"   201 "${BOB[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=bobw/1:get&kind=function&$WALL"
  code   "[$m] alice grants bob verb read"                  204 "${A[@]}" -X PUT -H "$JA" -d '{"read":["owner","sub:bob"]}' "$B/act/bobw/1:get/policy"
  warns  "[$m] bob's redeploy with verb read is told"       201 "$WARN_OBJECT_GET" "${BOB[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=bobw/1:get&kind=function&$WALL"
  nowarn "[$m] an absent object gets no advisory"           201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=nobodyx/1:get&kind=function&$WALL"
}

# suite_advisory_inherit <label>: the baseline of a pattern route is its marked anchor's read.
suite_advisory_inherit() {
  local m="$1"
  local A=(-H "Authorization: Bearer $(mint alice)")
  local MOD="$B/act/modules"
  say "[$m] Accessor read-boundary advisory, prefix-policy inheritance"
  code   "[$m] alice PUT anchor adx"                        201 "${A[@]}" -X PUT -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner","role:staff"],"write":["owner"],"delete":["owner"]}}' "$B/act/adx"
  warns  "[$m] role:staff read is uncovered by owner exec"  201 "$WARN_INSTANCE_GET" "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=adx/{id}:get&kind=function&$WALL"
  code   "[$m] alice PUT anchor ady (owner only)"           201 "${A[@]}" -X PUT -H "$JA" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/act/ady"
  nowarn "[$m] owner-only anchor, owner-only accessor"      201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=ady/{id}:get&kind=function&$WALL"
  nowarn "[$m] wildcard before the last segment is silent"  201 "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=adz/{w}/pages/{p}:get&kind=function&$WALL"
}

# An accessor name takes over a data-plane request, so every deploy under one of the six names says so, whatever
# the verb's own policy: a body "warnings" entry and a Restact-Warning member. The policy of the object, not the
# accessor's execute, is the read and write boundary.
# name_cell <desc> <expect yes|no> <curl args...>: one deploy, headers and body from the same response.
name_cell() {
  local d="$1" want="$2"; shift 2; local out hdr bodyt
  out="$(curl -gs -D - "$@" | tr -d '\r')"
  case "$out" in HTTP/*" 201"*) ;; *) bad "$d: wanted HTTP 201, got: ${out:0:200}"; return;; esac
  hdr="$(printf '%s\n' "$out" | tr 'A-Z' 'a-z' | grep '^restact-warning:')"
  bodyt="$(printf '%s\n' "$out" | grep '"warnings"')"
  if [ "$want" = yes ]; then
    case "$hdr" in *accessor-name*) ;; *) bad "$d: no accessor-name member in Restact-Warning: '$hdr'"; return;; esac
    case "$bodyt" in *accessor*'$policy'*) ok "$d (header member and warnings entry)";; *) bad "$d: the warnings entry must say accessor and name \$policy: '$bodyt'";; esac
  else
    case "$hdr$bodyt" in *accessor-name*|*'$policy'*) bad "$d: unexpected accessor warning: '$hdr' '$bodyt'";; *) ok "$d (201, no accessor-name warning)";; esac
  fi
}
suite_accessor_name() {
  local m="$1" n k
  local A=(-H "Authorization: Bearer $(mint alice)")
  local MOD="$B/act/modules"
  say "[$m] A deploy under an accessor name warns that it takes over the data-plane request"
  for n in get list create update set delete; do
    case "$n" in get|list) k=function;; *) k=action;; esac
    name_cell "[$m] $n accessor deploy warns"        yes "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=an/{id}:$n&kind=$k&exec=public&$WALL"
    name_cell "[$m] $n accessor replace warns again" yes "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=an/{id}:$n&kind=$k&exec=public&$WALL"
  done
  name_cell "[$m] an ordinary name carries none"     no  "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=an/{id}:summarize&kind=function&exec=public&$WALL"
  # A born-private get carries the read-boundary member as well as the name one.
  local both; both="$(curl -gs -o /dev/null -D - "${A[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$MOD?verb=anb/{id}:get&kind=function&$WALL" | tr -d '\r' | tr 'A-Z' 'a-z' | grep '^restact-warning:')"
  case "$both" in *accessor-read-boundary*accessor-name*|*accessor-name*accessor-read-boundary*) ok "[$m] a narrow get carries both members";; *) bad "[$m] a narrow get must carry both members, got '$both'";; esac
}

if command -v openssl >/dev/null 2>&1; then
  say "Accessor advisory, in-process (HS256)"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit && suite_advisory "in-process+advisory" && suite_accessor_name "in-process+name"
  say "Accessor advisory, process isolation (HS256)"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_ISOLATION=process && suite_advisory "process+advisory" && suite_accessor_name "process+name"
  say "Accessor advisory, inheritance on (HS256)"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_POLICY_INHERITANCE=1 && suite_advisory_inherit "inherit+advisory"
  say "Accessor advisory, RESTACT_ACCESSOR_DISPATCH=off (HS256)"
  if start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_ACCESSOR_DISPATCH=off; then
    AOFF=(-H "Authorization: Bearer $(mint alice)")
    nowarn "[dispatch-off] born-private get deploys quiet"  201 "${AOFF[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=adoff/{id}:get&kind=function&$WALL"
    nowarn "[dispatch-off] policy write is quiet"           204 "${AOFF[@]}" -X PUT -H "$JA" -d '{"execute":"owner"}' "$B/act/adoff/{id}:get/policy"
    for n in get list create update set delete; do
      case "$n" in get|list) k=function;; *) k=action;; esac
      name_cell "[dispatch-off] $n deploys without the accessor warning" no "${AOFF[@]}" -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=adoffn/{id}:$n&kind=$k&exec=public&$WALL"
    done
  fi
else
  echo "skip: advisory legs need openssl to mint JWTs"
fi
say "Accessor advisory, open host (no auth)"
if start_host; then
  nowarn "[open] a born-owner accessor is not a boundary"   201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=adopen/{id}:get&kind=function&$WALL"
  warns  "[open] a matcher no anonymous caller meets warns"  204 "$WARN_INSTANCE_GET" -X PUT -H "$JA" -d '{"execute":"role:x"}' "$B/act/adopen/{id}:get/policy"
fi

say "Preconditions on accessor/verb routes, in-process (restact#576, #659)"
start_host && suite_precond "in-process"
say "Preconditions on accessor/verb routes, process isolation (restact#576, #659)"
start_host RESTACT_ISOLATION=process && suite_precond "process"

# suite_http_accessor <label>: an HTTP verb (ADR-0161) serving as an accessor. The client gets the verb's
# status, a status of 400 or more discards the accessor's writes, an accessor never redirects, and the
# verb sees the data-plane request's own method, in-process and under isolation. Python source verbs
# (a `handle` sets the status); RESTACT_REQUIRE_PY=1 turns a missing runner into a failure.
PYR="${RESTACT_PY_RUNNER_WASM:-examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"
PYH='Content-Type: text/x-python'
hdep() { local d="$1" verb="$2" kind="$3" src="$4"; code "$d" 201 -X POST -H "$PYH" --data-binary "$src" "$B/act/modules?verb=$verb&kind=$kind&lang=text/x-python&http=true&redirects=none&object=allow&exec=public&$WALL"; }
hk() { curl -gs "$B/act/$1" | sed -n 's/.*"k":"\([^"]*\)".*/\1/p'; }

suite_http_accessor() {
  local m="$1" r k
  say "[$m] HTTP-shaped verbs as accessors (ADR-0161 D15)"
  code "[$m] seed ha/1" 201 -X PUT -H "$JA" -d '{"k":"0"}' "$B/act/ha/1"
  code "[$m] seed hb/1" 201 -X PUT -H "$JA" -d '{"k":"0"}' "$B/act/hb/1"
  hdep "[$m] deploy ha/{id}:update answering 204 after a write" 'ha/%7Bid%7D:update' action "def handle(i):
    obj.set('k', '1')
    return {'status': 204}"
  hdep "[$m] deploy hb/{id}:update answering 409 after a write" 'hb/%7Bid%7D:update' action "def handle(i):
    obj.set('k', '2')
    return {'status': 409, 'body': 'taken'}"
  code "[$m] PUT to an :update accessor answering 204 is 204" 204 -X PUT -H "$JA" -d '{"k":"9"}' "$B/act/ha/1"
  k="$(hk ha/1)"; [ "$k" = 1 ] && ok "[$m] a 204 commits the accessor's write" || bad "[$m] a 204 should commit the write, k=$k"
  r="$(curl -gs -w '\n%{http_code}' -X PUT -H "$JA" -d '{"k":"9"}' "$B/act/hb/1")"
  [ "${r##*$'\n'}" = 409 ] && ok "[$m] the accessor's 409 is the client's 409" || bad "[$m] wanted 409, got '${r##*$'\n'}'"
  case "$r" in *taken*) ok "[$m] the 409 carries the verb's own body";; *) bad "[$m] the 409 lacks the verb's body: $r";; esac
  k="$(hk hb/1)"; [ "$k" = 0 ] && ok "[$m] a 409 leaves the object unchanged" || bad "[$m] a 409 must discard the write, k=$k"

  code "[$m] seed hg/1" 201 -X PUT -H "$JA" -d '{"k":"0"}' "$B/act/hg/1"
  hdep "[$m] deploy hg/{id}:get trying 302" 'hg/%7Bid%7D:get' function "def handle(i):
    return {'status': 302, 'headers': {'Location': '/elsewhere'}}"
  r="$(curl -gs -D - "$B/act/hg/1")"
  case "$r" in HTTP/*" 500"*) ok "[$m] a get accessor trying 302 is 500";; *) bad "[$m] a get accessor trying 302: wanted 500, got: $r";; esac
  case "$r" in *invalid-verb-response*) ok "[$m] ... invalid-verb-response";; *) bad "[$m] 500 lacks invalid-verb-response: $r";; esac
  case "$r" in *[Ll]ocation:*) bad "[$m] a Location was served from a get accessor";; *) ok "[$m] no Location is served";; esac

  code "[$m] seed hd/1" 201 -X PUT -H "$JA" -d '{"k":"0"}' "$B/act/hd/1"
  hdep "[$m] deploy hd/{id}:delete echoing its input" 'hd/%7Bid%7D:delete' action "def handle(i):
    return {'status': 200, 'body': 'ran:' + str(i)}"
  body "[$m] HTTP :delete serves a DELETE with ?_cascade=refuse" 'ran:' -X DELETE "$B/act/hd/1?_cascade=refuse"
  nbody "[$m] ... and does not see the parameter" '_cascade' -X DELETE "$B/act/hd/1?_cascade=refuse"

  # The accessor sees the request's method. The GET accessor is the control (it always saw GET).
  local M="def handle(i):
    return {'status': 200, 'body': request.method()}" pair verb meth obj
  for pair in get:GET:function update:PUT:action set:PATCH:action create:POST:action delete:DELETE:action; do
    verb="${pair%%:*}"; meth="${pair#*:}"; meth="${meth%%:*}"; obj="hm$verb"
    code "[$m] seed $obj/1" 201 -X PUT -H "$JA" -d '{"k":"0"}' "$B/act/$obj/1"
    hdep "[$m] deploy $obj/{id}:$verb" "$obj/%7Bid%7D:$verb" "${pair##*:}" "$M"
    r="$(curl -gs -X "$meth" -H "$JA" -d '{}' "$B/act/$obj/1")"
    [ "$r" = "$meth" ] && ok "[$m] the $verb accessor sees $meth" || bad "[$m] the $verb accessor: wanted $meth, got '$r'"
  done
}

if [ -f "$PYR" ]; then
  say "HTTP-shaped verbs as accessors, in-process"
  start_host RESTACT_VERB_HTTP_HANDLERS=1 RESTACT_PY_RUNNER_WASM="$PYR" && suite_http_accessor "in-process"
  say "HTTP-shaped verbs as accessors, process isolation"
  start_host RESTACT_VERB_HTTP_HANDLERS=1 RESTACT_PY_RUNNER_WASM="$PYR" RESTACT_ISOLATION=process && suite_http_accessor "process"
elif [ "${RESTACT_REQUIRE_PY:-0}" = 1 ]; then
  bad "Python runner missing ($PYR) but RESTACT_REQUIRE_PY=1: build it with scripts/build-py-runner.sh"
else
  say "skip: Python runner not built ($PYR)"
fi

# suite_operator <label> <binding>: an operator's object write asks before it runs an accessor somebody else owns
# or wrote, and X-Restact-Operator-Exempt carries the choice. The host names `sub:op` in RESTACT_ADMIN_REOWN.
XH=X-Restact-Operator-Exempt
# op_asked <desc> <accessor> curl-args: 403 forbidden whose detail names the accessor.
op_asked() {
  local d="$1" w="$2" g c; shift 2; g="$(curl -gs -w '\n%{http_code}' "$@")"; c="${g##*$'\n'}"; g="${g%$'\n'*}"
  if [ "$c" = 403 ] && printf '%s' "$g" | jq -e --arg n ":$w" '.restact_code == "forbidden" and (.detail | contains($n))' >/dev/null 2>&1
  then ok "$d (403 names :$w)"; else bad "$d — wanted 403 forbidden naming ':$w', got $c $g"; fi
}
# op_object <desc> <path>: alice's object holding k=0, which bob and the operator may write and delete.
op_object() {
  code "$1" 201 -H "$(au_bearer alice)" -X PUT -H "$JA" \
    -d '{"k":"0","$policy":{"read":["public"],"write":["owner","sub:bob","sub:op"],"delete":["owner","sub:bob","sub:op"]}}' "$B/act/$2"
}
# op_deploy <desc> <route> curl-args: alice deploys an action accessor.
op_deploy() {
  local d="$1" v="$2"; shift 2
  code "$d" 201 -H "$(au_bearer alice)" -X POST "$@" "$B/act/modules?verb=$v&kind=action&exec=public&$WALL"
}
suite_operator() {
  local m="$1" binding="$2" OPR ALICE BOB o
  OPR="$(au_bearer op)"; ALICE="$(au_bearer alice)"; BOB="$(au_bearer bob)"
  local CW=(-H 'Content-Type: application/wasm' --data-binary @"$OP") PUTV=(-X PUT --data-binary 'set k v')
  say "[$m] an operator's object write and accessor verbs"
  for o in opw/1 opw/2 opw/3 opw/4 opw/5; do op_object "[$m] alice creates $o" "$o"; done
  for o in opw/1 opw/2 opw/3; do op_deploy "[$m] alice deploys $o:update (component)" "$o:update" "${CW[@]}"; done
  op_deploy "[$m] alice deploys opw/4:delete (component)" opw/4:delete "${CW[@]}"

  op_asked "[$m] operator PUT over alice's :update" update -H "$OPR" "${PUTV[@]}" "$B/act/opw/1"
  op_asked "[$m] ... the ancestor-claim value alone makes no choice" update -H "$OPR" -H "$XH: ancestor-claim" "${PUTV[@]}" "$B/act/opw/1"
  body "[$m] ... and nothing ran" '"k":"0"' "$B/act/opw/1"
  body "[$m] control: bob's PUT runs the accessor" 'ok' -H "$BOB" "${PUTV[@]}" "$B/act/opw/1"
  body "[$m] ... and writes" '"k":"v"' "$B/act/opw/1"
  op_asked "[$m] operator DELETE over alice's :delete" delete -H "$OPR" -X DELETE "$B/act/opw/4"
  code "[$m] ... the object stands" 200 "$B/act/opw/4"

  code "[$m] skip-accessor from a writer" 403 -H "$BOB" -H "$XH: skip-accessor" "${PUTV[@]}" "$B/act/opw/2"
  code "[$m] skip-accessor from the object's owner" 403 -H "$ALICE" -H "$XH: skip-accessor" "${PUTV[@]}" "$B/act/opw/2"
  code "[$m] both values from the operator" 400 -H "$OPR" -H "$XH: run-accessor, skip-accessor" "${PUTV[@]}" "$B/act/opw/2"
  code "[$m] both values from a writer" 403 -H "$BOB" -H "$XH: run-accessor, skip-accessor" "${PUTV[@]}" "$B/act/opw/2"
  body "[$m] ... none of them ran the accessor or wrote" '"k":"0"' "$B/act/opw/2"
  body "[$m] run-accessor runs it" 'ok' -H "$OPR" -H "$XH: run-accessor" "${PUTV[@]}" "$B/act/opw/2"
  body "[$m] ... and writes" '"k":"v"' "$B/act/opw/2"
  code "[$m] skip-accessor writes the stored object" 204 -H "$OPR" -H "$XH: skip-accessor" -X PUT -H "$JA" -d '{"k":"plain"}' "$B/act/opw/3"
  body "[$m] ... as sent" '"k":"plain"' "$B/act/opw/3"
  # A coupled binding's delete also removes the anchored verbs, which the operator has no authority over.
  if [ "$binding" = strict ]; then
    code "[$m] skip-accessor DELETE over alice's anchored verb" 403 -H "$OPR" -H "$XH: skip-accessor" -X DELETE "$B/act/opw/4"
    code "[$m] ... the object stands" 200 "$B/act/opw/4"
  else
    code "[$m] skip-accessor DELETE removes the stored object" 204 -H "$OPR" -H "$XH: skip-accessor" -X DELETE "$B/act/opw/4"
    code "[$m] ... it is gone" 404 "$B/act/opw/4"
  fi
  code "[$m] skip-accessor DELETE with no accessor is the plain delete" 204 -H "$OPR" -H "$XH: skip-accessor" -X DELETE "$B/act/opw/5"
  for o in opw/3 opw/5; do
    if grep -F "$o" "$LOG" | grep -q skip-accessor; then ok "[$m] the operator log names $o and the choice"
    else bad "[$m] no operator log line naming $o and skip-accessor"; fi
  done
  if grep -F "operator accessor choice: run-accessor by " "$LOG" | grep -qF "on PUT 'opw/2'"; then ok "[$m] the operator log names run-accessor"
  else bad "[$m] no operator log line naming opw/2 and run-accessor"; fi

  local JSR=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
  if [ ! -f "$JSR" ]; then
    if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then bad "[$m] JS runner missing ($JSR)"; else say "[$m] skip: JS runner not built"; fi
    return
  fi
  local JS=(-H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ obj.set("ran","1"); return "ran"; }')
  local name meth
  for name in set:PATCH create:POST; do
    meth="${name#*:}"; name="${name%:*}"; o="opj/$name"
    op_object "[$m] alice creates $o" "$o"
    code "[$m] alice deploys $o:$name (JS)" 201 -H "$ALICE" -X POST "${JS[@]}" "$B/act/modules?verb=$o:$name&kind=action&exec=public&lang=text/javascript&$WALL"
    op_asked "[$m] operator $meth over alice's :$name" "$name" -H "$OPR" -X "$meth" -H "$JA" -d '{"k":"v"}' "$B/act/$o"
    code "[$m] skip-accessor on $meth" 400 -H "$OPR" -H "$XH: skip-accessor" -X "$meth" -H "$JA" -d '{"k":"v"}' "$B/act/$o"
    nbody "[$m] ... neither ran the accessor" '"ran"' "$B/act/$o"
    body "[$m] run-accessor runs :$name" 'ran' -H "$OPR" -H "$XH: run-accessor" -X "$meth" -H "$JA" -d '{"k":"v"}' "$B/act/$o"
    body "[$m] ... and it wrote" '"ran"' "$B/act/$o"
  done
}
for binding in implicit strict; do
  start_host RESTACT_JWT_SECRET="$JWT_KEY" RESTACT_ADMIN_REOWN=sub:op RESTACT_OBJECT_BINDING="$binding" && suite_operator "operator/in-process/$binding" "$binding"
  start_host RESTACT_JWT_SECRET="$JWT_KEY" RESTACT_ADMIN_REOWN=sub:op RESTACT_OBJECT_BINDING="$binding" RESTACT_ISOLATION=process && suite_operator "operator/process/$binding" "$binding"
done

# Accessor dispatch can be disabled, falling back to stored data on the same routes.
say "RESTACT_ACCESSOR_DISPATCH=off — CRUD always serves stored data"
start_host RESTACT_ACCESSOR_DISPATCH=off || true
code "[off] deploy nodisp/{id}:get (function)" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$WC" "$B/act/modules?verb=nodisp/{id}:get&kind=function&$WALL"
code "[off] PUT nodisp/1 data -> 201"          201 -X PUT -H "$JA" -d '{"z":"9"}' "$B/act/nodisp/1"
body "[off] GET nodisp/1 serves stored data"   '"z"' -X GET "$B/act/nodisp/1"
refused "[off] with dispatch off the object read takes no input" input "$B/act/nodisp/1?input=x"
body "[off] discovery accessorDispatch=false"  '"accessorDispatch":false' -X GET "$B/.well-known/restact"
nbody "[off] no bare-path-accessor feature"    'bare-path-accessor-dispatch' -X GET "$B/.well-known/restact"
nbody "[off] no set-list-accessors feature"    'set-list-accessors' -X GET "$B/.well-known/restact"

printf '\n\033[1;34m==>\033[0m Results: \033[32m%d passed\033[0m, \033[31m%d failed\033[0m\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
