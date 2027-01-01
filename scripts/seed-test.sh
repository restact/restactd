#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Startup seeding from operator directories (RESTACT_SEED_DIRS, ADR-0193, restactd#2000), live on both
# executor backends. Covers: nothing seeded when the variable is unset or empty; records written as the
# manifest says; an Fs restart that reapplies without duplicating; a tenant's route, anchor and object
# refused (required entries refuse the boot, optional ones warn); a sample of the plan errors (exit 1,
# nothing written); optional entries that skip; POST /admin/reset re-seeding and its two failure modes;
# a signed-out caller changing no seeded object through a public verb (JS runner); and the repository's own bundles
# compared with their files. The exhaustive plan-error list is
# host/tests/seed_dirs.rs.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=127.0.0.1:$RESTACT_TEST_PORT
curl -sf "$B/healthz" >/dev/null 2>&1 && { echo "error: a host already answers on :$RESTACT_TEST_PORT; pick a free RESTACT_TEST_PORT" >&2; exit 2; }
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy (restact#342)
JA='Content-Type: application/json'
SECRET="seed-test-hs256-secret-0123456789abcdef-xyz"
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init seed; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
JS_HELLO='function invoke(i){ return "hello"; }'

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d - wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d - wanted *$w*, got '${g:0:200}'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d - must NOT contain *$w*, got '${g:0:200}'";; *) ok "$d";; esac; }
inlog() { grep -q -- "$2" "$LOG" 2>/dev/null && ok "$1" || bad "$1 - no '$2' in the host log"; }
notinlog() { grep -q -- "$2" "$LOG" 2>/dev/null && bad "$1 - found '$2' in the host log" || ok "$1"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; test_host_kill_port; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

# The legacy example variables never reach these hosts: only RESTACT_SEED_DIRS may seed.
run_host() { env -u RESTACT_SEED_DIRS -u RESTACT_EXAMPLES -u RESTACT_DOCS_DIR -u RESTACT_DEMO_WASM "$@" ./target/debug/restactd >"$LOG" 2>&1 & HOST=$!; test_host_adopt "$HOST"; }
wait_up() { for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; kill -0 "$HOST" 2>/dev/null || return 1; sleep 0.1; done; return 1; }

# start_host DIRS [KEY=VAL...] - a fresh data dir. DIRS may be empty (the variable is then set empty); "-" leaves it unset.
start_host() {
  stop_host; [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-seed.XXXXXX")"
  start_host_same "$@"
}
start_host_same() {
  local dirs="$1"; shift; stop_host
  local sd=(RESTACT_SEED_DIRS="$dirs"); [ "$dirs" = "-" ] && sd=()
  run_host RESTACT_DATA_DIR="$DATA" "${sd[@]}" "$@"
  wait_up || { bad "host failed to start (see $LOG)"; return 1; }
}
# refuses DESC DIRS [KEY=VAL...] - the host exits 1 by itself and the store holds nothing named $REFUSE_PROBE (default sdprobe).
refuses() {
  local d="$1" dirs="$2"; shift 2; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-seed.XXXXXX")"
  run_host RESTACT_DATA_DIR="$DATA" RESTACT_SEED_DIRS="$dirs" "$@"
  if test_host_wait_exit "$HOST" 60 curl -sf "$B/healthz" && [ "$TEST_HOST_EXIT" = 1 ]; then ok "$d (exit 1)"
  else bad "$d - wanted exit 1, got: $(test_host_not_refused "$LOG")"; fi
  HOST=
  grep -rqa "${REFUSE_PROBE:-sdprobe}" "$DATA/store" 2>/dev/null && bad "$d - the store holds what the bundle would write" || ok "$d - nothing written"
}
mint() { RESTACT_JWT_SECRET="$SECRET" ./target/debug/restactd token mint --sub "$1" --ttl 10m; }
# mkbundle DIR MANIFEST - a seed directory with the manifest and the stock files.
mkbundle() { mkdir -p "$1"; printf '%s' "$2" >"$1/restact-seed.json"; printf '%s' "$JS_HELLO" >"$1/ok.js"; printf 'text body' >"$1/body.txt"; }
PROBE='{"object":"sdprobe/first","members":{"k":"v"}}'
strip() { sed -E 's/"[A-Za-z]*AtUnix":[0-9]+,?//g; s/,\}/}/g'; }

W="$RUN_DIR/bundles"; mkdir -p "$W"
HAVE_JS=0; [ -f "$JS_RUNNER" ] && HAVE_JS=1
if [ "$HAVE_JS" = 0 ] && [ "${RESTACT_REQUIRE_JS:-}" = 1 ]; then echo "RESTACT_REQUIRE_JS=1 but $JS_RUNNER is missing" >&2; exit 2; fi

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }

cells() {
  local p="$1"; shift
  local b1="$W/$p-basic" tag="sd$p"
  local js=''
  [ "$HAVE_JS" = 1 ] && js=',{"verb":"'"$tag"':go","module":"ok.js","exec":"role:editor"},{"verb":"'"$tag"':pub","module":"ok.js"}'
  mkbundle "$b1" '{"restact_seed":1,"entries":[{"object":"'"$tag"'/a","members":{"k":"v","n":3},"text":{"body":"body.txt"}},{"object":"'"$tag"'/pol","members":{"$policy":{"read":["public"],"write":["owner"]}}}'"$js"']}'

  say "[$p] the variable is the only switch"
  start_host "$b1" "$@" || return 0
  code "[$p] control: a named bundle seeds its object" 200 "$B/act/$tag/a"
  body "[$p] members are written as the manifest says" '"n":3' "$B/act/$tag/a"
  body "[$p] a text member is the file's text" 'text body' "$B/act/$tag/a"
  inlog "[$p] a seed: summary line is printed" '^seed:'
  if [ "$HAVE_JS" = 1 ]; then
    body "[$p] the default execute is public" 'public' "$B/act/$tag:pub/policy"
    body "[$p] exec replaces the execute matcher" 'role:editor' "$B/act/$tag:go/policy"
    body "[$p] the owner is anonymous" '"owner":"anonymous"' "$B/act/$tag:pub/history"
    nbody "[$p] there is no deployer" 'deployedBy' "$B/act/$tag:pub/history"
    nbody "[$p] every grant is deny unless listed" 'plugin/object' "$B/act/$tag:pub/meta"
  fi
  start_host - "$@" || return 0
  code "[$p] unset: nothing is seeded" 404 "$B/act/$tag/a"
  notinlog "[$p] unset: no seed: line" '^seed:'
  start_host "" "$@" || return 0
  code "[$p] empty: nothing is seeded" 404 "$B/act/$tag/a"
  notinlog "[$p] empty: no seed: line" '^seed:'
  [ "$HAVE_JS" = 1 ] && code "[$p] the JS tier still registers" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$JS_HELLO" "$B/act/modules?verb=mine:hello&kind=action&lang=text/javascript&$WALL"

  say "[$p] a restart reapplies without duplicating (Fs)"
  start_host "$b1" "$@" || return 0
  local before after
  before="$(curl -gs "$B/act/$tag/a"; curl -gs "$B/act/$tag/pol?meta=policy"; [ "$HAVE_JS" = 1 ] && curl -gs "$B/act/$tag:pub/history" | strip)"
  start_host_same "$b1" "$@" || return 0
  after="$(curl -gs "$B/act/$tag/a"; curl -gs "$B/act/$tag/pol?meta=policy"; [ "$HAVE_JS" = 1 ] && curl -gs "$B/act/$tag:pub/history" | strip)"
  [ -n "$before" ] && [ "$before" = "$after" ] && ok "[$p] the records are the same after a restart" || bad "[$p] restart changed the records: '${before:0:200}' vs '${after:0:200}'"
  [ "$HAVE_JS" = 1 ] && body "[$p] a restart adds no history entry" '"history":[]' "$B/act/$tag:pub/history"

  say "[$p] plan errors: exit 1 and nothing written"
  local n=0 m
  for m in '{ not json' \
           '{"restact_seed":2,"entries":[]}' \
           '{"restact_seed":1,"entries":['"$PROBE"',{"object":"sdbad/o","bogus":1}]}' \
           '{"restact_seed":1,"entries":['"$PROBE"',{"verb":"sdbad:a","module":"/etc/hostname"}]}' \
           '{"restact_seed":1,"entries":['"$PROBE"',{"verb":"sdbad:a","module":"../ok.js"}]}' \
           '{"restact_seed":1,"entries":['"$PROBE"',{"verb":"sdbad:a","module":"nope.js"}]}' \
           '{"restact_seed":1,"entries":['"$PROBE"',{"verb":"sdbad:a","module":"ok.js"},{"verb":"sdbad:a","module":"ok.js"}]}' \
           '{"restact_seed":1,"entries":['"$PROBE"',{"verb":"sdbad:a","module":"ok.js","runs_as":"owner"}]}' \
           '{"restact_seed":1,"entries":['"$PROBE"',{"object":"sdbad/o","members":{"$owner":"alice"}}]}' \
           '{"restact_seed":1,"entries":['"$PROBE"',{"object":"@shared/x"}]}'; do
    n=$((n+1)); mkbundle "$W/$p-bad$n" "$m"
    refuses "[$p] plan error $n" "$W/$p-bad$n" "$@"
  done
  mkbundle "$W/$p-ok" '{"restact_seed":1,"entries":['"$PROBE"']}'
  refuses "[$p] a missing second directory" "$W/$p-ok:$W/$p-absent" "$@"
  refuses "[$p] an empty list element" "$W/$p-ok::$W/$p-ok" "$@"
  mkbundle "$W/$p-link" '{"restact_seed":1,"entries":['"$PROBE"',{"verb":"sdbad:a","module":"esc.js"}]}'
  ln -sf /etc/hostname "$W/$p-link/esc.js"
  refuses "[$p] a symlink out of the root" "$W/$p-link" "$@"

  say "[$p] optional entries skip"
  mkbundle "$W/$p-opt" '{"restact_seed":1,"entries":[{"object":"sdop/a","text":{"body":"missing.txt"},"optional":true},{"verb":"sdop:js","module":"ok.js","optional":true},{"object":"sdop/ok","members":{"k":"v"}}]}'
  start_host "$W/$p-opt" RESTACT_JS_RUNNER_WASM=off "$@" || return 0
  code "[$p] the valid entry seeds" 200 "$B/act/sdop/ok"
  code "[$p] the entry with a missing file is skipped" 404 "$B/act/sdop/a"
  code "[$p] the script entry without its tier is skipped" 404 "$B/act/sdop:js/meta"
  inlog "[$p] a skip line names the object" 'seed:.*sdop/a'
  inlog "[$p] a skip line names the verb" 'seed:.*sdop:js'
  inlog "[$p] the summary counts two skips and no failure" 'skipped 2.*failed 0\|failed 0.*skipped 2'

  say "[$p] reset applies the seeds again; a broken manifest wipes nothing"
  mkbundle "$W/$p-rs" '{"restact_seed":1,"entries":[{"object":"sdrs/a","members":{"k":"v"}}]}'
  start_host "$W/$p-rs" RESTACT_ADMIN_RESET=public "$@" || return 0
  curl -gs -o /dev/null -X PUT -H "$JA" -d '{"k":1}' "$B/act/sdrs-tenant/x"
  code "[$p] reset" 200 -X POST "$B/admin/reset"
  code "[$p] the wipe removed the tenant object" 404 "$B/act/sdrs-tenant/x"
  body "[$p] the reset applied the seeds again" '"k":"v"' "$B/act/sdrs/a"
  curl -gs -o /dev/null -X PUT -H "$JA" -d '{"k":2}' "$B/act/sdrs-tenant/y"
  printf '{ broken' >"$W/$p-rs/restact-seed.json"
  code "[$p] a manifest that no longer plans refuses the reset" 500 -X POST "$B/admin/reset"
  code "[$p] ... and nothing was wiped" 200 "$B/act/sdrs-tenant/y"
  if [ "$HAVE_JS" = 1 ]; then
    mkbundle "$W/$p-rs2" '{"restact_seed":1,"entries":[{"object":"sdrf/a","members":{"k":"v"}},{"verb":"sdrf:go","module":"ok.js"}]}'
    start_host "$W/$p-rs2" RESTACT_ADMIN_RESET=public "$@" || return 0
    curl -gs -o /dev/null -X PUT -H "$JA" -d '{"k":1}' "$B/act/sdrf-tenant/x"
    printf 'function invoke( {{{' >"$W/$p-rs2/ok.js"
    body "[$p] a required entry that fails after the wipe is 500 'store reset'" 'store reset' -X POST "$B/admin/reset"
    code "[$p] the wipe happened" 404 "$B/act/sdrf-tenant/x"
    code "[$p] the host keeps serving" 200 "$B/healthz"
  fi

  say "[$p] a tenant's route, anchor and object are never taken"
  if [ "$HAVE_JS" = 1 ]; then
    start_host - RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=strict "$@" || return 0
    local alice; alice="$(mint alice)"; local AH=(-H "Authorization: Bearer $alice")
    curl -gs -o /dev/null "${AH[@]}" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/sdten"
    curl -gs -o /dev/null "${AH[@]}" -X PUT -H "$JA" -d '{"title":"alice note"}' "$B/act/notes"
    code "[$p] the tenant deploys sdten:mine" 201 "${AH[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "tenant"; }' "$B/act/modules?verb=sdten:mine&kind=action&lang=text/javascript&$WALL"
    mkbundle "$W/$p-ten" '{"restact_seed":1,"entries":[{"verb":"sdten:mine","module":"ok.js"}]}'
    stop_host
    run_host RESTACT_DATA_DIR="$DATA" RESTACT_SEED_DIRS="$W/$p-ten" RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=strict "$@"
    if test_host_wait_exit "$HOST" 60 curl -sf "$B/healthz" && [ "$TEST_HOST_EXIT" = 1 ]; then ok "[$p] a required seed on a tenant's route refuses the boot"; else bad "[$p] required foreign route: $(test_host_not_refused "$LOG")"; fi
    HOST=
    inlog "[$p] ... naming the route" 'sdten:mine'
    mkbundle "$W/$p-ten2" '{"restact_seed":1,"entries":[{"verb":"sdten:mine","module":"ok.js","optional":true},{"verb":"notes:get","module":"ok.js","kind":"function","optional":true},{"verb":"ctrl:hello","module":"ok.js","kind":"function","optional":true}]}'
    start_host_same "$W/$p-ten2" RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=strict "$@" || return 0
    inlog "[$p] an optional refusal warns" 'warning.*sdten:mine'
    body "[$p] the tenant keeps the route" '"owner":"alice"' "${AH[@]}" "$B/act/sdten:mine/history"
    body "[$p] ... and its code still runs" 'tenant' "${AH[@]}" -X POST -d '{}' "$B/act/sdten:mine"
    code "[$p] no accessor on the tenant's anchor" 404 "${AH[@]}" "$B/act/notes:get/meta"
    body "[$p] the tenant's object is unchanged" 'alice note' "${AH[@]}" "$B/act/notes"
    body "[$p] control: a seed on an absent anchor deploys as anonymous" '"owner":"anonymous"' "$B/act/ctrl:hello/history"
  fi

  say "[$p] a verb entry is refused where an HTTP deploy would be, at a native verb"
  if [ "$HAVE_JS" = 1 ]; then
    mkbundle "$W/$p-nat" '{"restact_seed":1,"entries":[{"verb":"ctr/{id}:bump","module":"ok.js","optional":true},{"verb":"notes/7:get","module":"ok.js","kind":"function","optional":true},{"verb":"ctr/7:bump","module":"ok.js","optional":true},{"verb":"sdnat/{id}:go","module":"ok.js","optional":true}]}'
    start_host "$W/$p-nat" RESTACT_DEMO_NATIVE=1 "$@" || return 0
    inlog "[$p] an optional entry at a native's own key warns" 'warning.*ctr/{id}:bump.*cannot be written'
    inlog "[$p] one below a shadow-denying native warns" 'warning.*notes/7:get.*covers this route'
    inlog "[$p] the summary counts the two failures" 'seed: .*failed 2'
    code "[$p] a native that allows shadowing leaves the route to the seed" 200 "$B/act/ctr/7:bump/meta"
    code "[$p] control: another route of the bundle was seeded" 200 "$B/act/sdnat/{id}:go/meta"
    # A native's history is always 404, so look again on the same data without the native or the seed.
    start_host_same "" "$@" || return 0
    code "[$p] nothing was stored at the native's key" 404 "$B/act/ctr/{id}:bump/history"
    code "[$p] nothing was stored under the shadow-denying native" 404 "$B/act/notes/7:get/history"
    code "[$p] control: the allowed route's record is there" 200 "$B/act/ctr/7:bump/history"
    mkbundle "$W/$p-nat2" '{"restact_seed":1,"entries":[{"verb":"notes/7:get","module":"ok.js","kind":"function"}]}'
    REFUSE_PROBE='notes/7' refuses "[$p] a required entry under a shadow-denying native refuses the boot" "$W/$p-nat2" RESTACT_DEMO_NATIVE=1 "$@"
    inlog "[$p] ... naming the route" 'notes/7:get'
  fi
  # The repository bundles hold no native's route.
  start_host "$PWD/examples:$PWD/scripts/fixtures/docs" RESTACT_DEMO_NATIVE=1 "$@" || return 0
  if grep '^seed: ' "$LOG" | grep -qv 'failed 0$'; then bad "[$p] a repository bundle failed under RESTACT_DEMO_NATIVE=1: $(grep '^seed: ' "$LOG" | tr '\n' '|')"; else ok "[$p] the repository bundles seed with no failure beside the demo natives"; fi
}

# A folder that names `create` (ADR-0232): the server's own write asks `write`, so its seeds are stored as before.
# create_right_seeds LABEL PREFIX [KEY=VAL...]
create_right_seeds() {
  local p="$1" x="$2" d="$W/$1-create" opts; shift 2
  opts=(RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=strict RESTACT_POLICY_INHERITANCE=1)
  local rules='"read":["public"],"create":["role:member"],"write":["owner"]'

  say "[$p] a seed below a folder that names create is stored"
  mkbundle "$d" '{"restact_seed":1,"entries":[{"object":"'"$x"'/dir","members":{"$policy":{"inherit":true,'"$rules"'}}},{"object":"'"$x"'/dir/item","members":{"k":"v"}}]}'
  start_host "$d" "${opts[@]}" "$@" || return 0
  body "[$p] the entry below the folder is stored" '"k":"v"' "$B/act/$x/dir/item"
  if grep '^seed: ' "$LOG" | grep -qv 'failed 0$'; then bad "[$p] an entry failed: $(grep '^seed: ' "$LOG")"; else ok "[$p] no entry failed"; fi
  local tok; tok="$(RESTACT_JWT_SECRET="$SECRET" ./target/debug/restactd token mint --sub mia --role member --ttl 10m)"
  code "[$p] premise: the folder's create rule is in force" 201 -X PUT -H "Authorization: Bearer $tok" -H "$JA" -d '{"k":"w"}' "$B/act/$x/dir/own"
  start_host_same "$d" "${opts[@]}" "$@" || return 0
  body "[$p] ... and a restart applies it again" '"k":"v"' "$B/act/$x/dir/item"

  say "[$p] create beside no inherit refuses the boot"
  mkbundle "$d-bad" '{"restact_seed":1,"entries":[{"object":"'"$x"'-bad","members":{"$policy":{'"$rules"'}}}]}'
  REFUSE_PROBE="$x-bad" refuses "[$p] a seeded folder with create and no inherit" "$d-bad" "${opts[@]}" "$@"
  inlog "[$p] ... naming the object" "$x-bad"
}

# A signed-out caller and seeded content: `anonymous` owns the record, yet `owner` in it is nobody without a credential.
# signed_out LABEL PREFIX [KEY=VAL...]
signed_out() {
  local p="$1" x="$2" d="$W/$1-signed-out" path op; shift 2
  local own='"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}'
  # The first verb's backing object is '$x', which nobody may create above entries that already stand.
  local seededjson='{"restact_seed":1,"entries":[{"verb":"'"$x"'/{id}:near","module":"near.js","object":"allow","wall_ms":30000},{"object":"'"$x"'/plain","members":{"m":"orig"}},{"object":"'"$x"'/ruled","members":{"m":"orig",'"$own"'}},{"object":"'"$x"'/dir","members":{"m":"orig","$policy":{"read":["public"],"write":["owner"],"delete":["owner"],"inherit":true}}},{"object":"'"$x"'/dir/item","members":{"m":"orig"}},{"object":"'"$x"'/open","members":{"m":"orig","$policy":{"read":["public"],"write":["public"]}}},{"verb":"'"$x"'/room:hi","module":"ok.js"}]}'
  local far='function invoke(i){ var o=JSON.parse(i), p=o.p; try {
    if(o.op==="set") obj.setAt(p,"m","changed"); else if(o.op==="cas") obj.setAtIf(p,"m","changed","orig"); else if(o.op==="remove") obj.removeAt(p,"m");
    else if(o.op==="rmbytes") obj.removeBytesAt(p); else if(o.op==="delete") obj.deleteAt(p);
    else if(o.op==="mark") obj.setAt(p,"$seeded","1"); else return "no such op";
    return "went through"; } catch(e) { return "refused:"+String(e&&e.message); } }'
  local near='function invoke(i){ var op=JSON.parse(i).op; if(op==="set") obj.set("m","changed"); else if(op==="remove") obj.remove("m"); else obj.delete(); return "went through"; }'
  local opts=(RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=strict RESTACT_POLICY_INHERITANCE=1)
  local ops="set remove rmbytes delete"
  case " $* " in *atomic-invocation*) ;; *) ops="$ops cas";; esac

  say "[$p] a signed-out caller changes no seeded object through a public verb"
  mkbundle "$d" "$seededjson"; printf '%s' "$near" >"$d/near.js"
  start_host "$d" "${opts[@]}" "$@" || return 0
  local tok; tok="$(mint alice)"; local AH=(-H "Authorization: Bearer $tok")
  local JS=(-X POST -H 'Content-Type: text/javascript')
  curl -gs -o /dev/null "${AH[@]}" -X PUT -H "$JA" -d '{"k":"v"}' "$B/act/$x-tools"
  code "[$p] alice deploys a public action that writes elsewhere" 201 "${AH[@]}" "${JS[@]}" --data-binary "$far" "$B/act/modules?verb=$x-tools:far&kind=action&exec=public&lang=text/javascript&object=allow&$WALL"
  far() { curl -gs -X POST -d '{"op":"'"$1"'","p":"'"$2"'"}' "$B/act/$x-tools:far"; }
  local before after got
  for path in $x/plain $x/ruled $x/dir $x/dir/item $x/room; do
    before="$(curl -gsi "$B/act/$path" | grep -vi '^date:')"
    case "$before" in *200*) ;; *) bad "[$p] control: $path is readable - got '${before:0:200}'";; esac
    for op in $ops; do
      got="$(far "$op" "$path")"
      case "$got" in refused:*forbidden*) ok "[$p] $op at $path is refused";; *) bad "[$p] $op at $path - got '${got:0:200}'";; esac
    done
    after="$(curl -gsi "$B/act/$path" | grep -vi '^date:')"
    [ "$before" = "$after" ] && ok "[$p] $path is unchanged" || bad "[$p] $path changed: '${after:0:300}'"
  done
  got="$(far set "$x/dir/new")"
  case "$got" in refused:*forbidden*) ok "[$p] nothing is created below the seeded folder";; *) bad "[$p] a creation below the seeded folder - got '${got:0:200}'";; esac
  code "[$p] ... and nothing is there" 404 "${AH[@]}" "$B/act/$x/dir/new"
  for path in plain ruled; do
    for op in set remove delete; do
      code "[$p] a call on $x/$path that would $op it" 403 -X POST -d '{"op":"'"$op"'"}' "$B/act/$x/$path:near"
    done
    body "[$p] $x/$path is unchanged" '"m":"orig"' "$B/act/$x/$path"
  done
  code "[$p] a call on a seeded object that only answers still runs" 200 -X POST -d '{}' "$B/act/$x/room:hi"

  say "[$p] what stays open to a signed-out caller"
  body "[$p] a seeded object that says write public takes the write" 'went through' -X POST -d '{"op":"set","p":"'"$x"'/open"}' "$B/act/$x-tools:far"
  body "[$p] ... and holds it" '"m":"changed"' "$B/act/$x/open"
  for op in set set remove delete; do
    body "[$p] $op on an object the caller made itself" 'went through' -X POST -d '{"op":"'"$op"'","p":"'"$x"'-own"}' "$B/act/$x-tools:far"
  done

  say "[$p] the mark is the host's own"
  for path in plain ruled dir open room; do
    nbody "[$p] $path: no mark in the object" '$seeded' "${AH[@]}" "$B/act/$x/$path"
    nbody "[$p] $path: no mark in its description" '$seeded' "${AH[@]}" "$B/act/$x/$path?meta=policy"
  done
  notinlog "[$p] no mark in the log" '[$]seeded'
  code "[$p] a client may not send it" 400 "${AH[@]}" -X PUT -H "$JA" -d '{"k":"v","$seeded":"1"}' "$B/act/$x-mine"
  body "[$p] a verb may not set it" 'refused:' -X POST -d '{"op":"mark","p":"'"$x"'-mine"}' "$B/act/$x-tools:far"

  say "[$p] a restart seeds again, changed content too"
  mkbundle "$d" "${seededjson//orig/second}"
  start_host_same "$d" "${opts[@]}" "$@" || return 0
  for path in plain ruled dir dir/item open; do body "[$p] $path holds the new content" '"m":"second"' "$B/act/$x/$path"; done
  if grep '^seed: ' "$LOG" | grep -qv 'failed 0$'; then bad "[$p] an entry failed: $(grep '^seed: ' "$LOG")"; else ok "[$p] no entry failed"; fi
  code "[$p] the seeded verb on an object of the first boot still runs" 200 -X POST -d '{}' "$B/act/$x/room:hi"

  say "[$p] without authentication the caller is the owner, and the mark follows"
  start_host_same "$d" "${opts[@]:2}" "$@" || return 0   # neither authentication nor a binding mode
  for path in $x/plain $x/room; do body "[$p] an open server's caller writes $path through the verb" 'went through' -X POST -d '{"op":"set","p":"'"$path"'"}' "$B/act/$x-tools:far"; done
  code "[$p] ... and directly" 204 -X PUT -H "$JA" -d '{"m":"mine"}' "$B/act/$x/plain"
  start_host_same "$d" "${opts[@]}" "$@" || return 0
  for path in $x/plain $x/room; do body "[$p] with authentication back, $path is closed again" 'forbidden' -X POST -d '{"op":"set","p":"'"$path"'"}' "$B/act/$x-tools:far"; done

  say "[$p] the mark is stored: a restored checkpoint keeps it, with nothing seeded again"
  local snap
  start_host_same "$d" "${opts[@]}" RESTACT_ADMIN_CHECKPOINT=sub:alice "$@" || return 0
  body "[$p] alice takes a checkpoint" '"checkpoint":true' -X POST "${AH[@]}" "$B/admin/checkpoint"
  stop_host
  snap="$(ls "$DATA/snapshots")"
  [ -n "$snap" ] && [ -d "$DATA/snapshots/$snap/store" ] || { bad "[$p] no snapshot was written"; return 0; }
  rm -rf "$DATA/store"; cp -R "$DATA/snapshots/$snap/." "$DATA/"; rm -f "$DATA/CHECKPOINT.json"
  start_host_same - "${opts[@]}" "$@" || return 0
  for path in $x/plain $x/room; do body "[$p] $path is still closed after the restore" 'forbidden' -X POST -d '{"op":"delete","p":"'"$path"'"}' "$B/act/$x-tools:far"; done
}

# The repository's own bundles: every record and docs object compared with its manifest entry and file.
CHECK="$RUN_DIR/check-bundles.py"
cat >"$CHECK" <<'PY'
import json, os, re, sys, urllib.request, urllib.error

base, root, dirs = sys.argv[1], sys.argv[2], sys.argv[3:]
bad = []

def component_imports(path):
    # The component names each import it declares in its import section. The host reports only the
    # granted interfaces, which would make an allow that was dropped look like a component that never asked.
    try:
        b = open(path, "rb").read()
    except OSError:
        return None
    if b"rest-act:plugin/" not in b:
        return None
    return {"plugin/" + m.decode() for m in re.findall(rb"rest-act:plugin/(compose|object|event)@", b)}

def get(path):
    try:
        with urllib.request.urlopen(base + path, timeout=30) as r:
            return json.loads(r.read().decode())
    except urllib.error.HTTPError as e:
        return {"__status": e.code}

for d in dirs:
    m = os.path.join(d, "restact-seed.json")
    if not os.path.isfile(m):
        bad.append("no manifest at " + m)
        continue
    for i, e in enumerate(json.load(open(m))["entries"]):
        if "verb" in e:
            route = e["verb"]
            if not os.path.isfile(os.path.join(d, e["module"])):
                continue  # an optional artifact that was not built
            meta = get("/act/%s/meta" % route)
            if "__status" in meta:
                bad.append("%s entry %d: %s is not deployed (%s)" % (d, i, route, meta["__status"]))
                continue
            v = meta["verb"]
            caps = json.dumps(v["capabilities"])
            imports = component_imports(os.path.join(d, e["module"])) if e["module"].endswith(".wasm") else None
            if e["module"].endswith(".wasm") and imports is None:
                bad.append("%s: cannot read the component's imports (unreadable, or it names no rest-act:plugin interface)" % route)
                imports = set()
            if v["kind"] != e.get("kind", "action"):
                bad.append("%s: kind %s" % (route, v["kind"]))
            for opt, iface in (("compose", "plugin/compose"), ("object", "plugin/object"), ("event", "plugin/event")):
                # An allow on a component shows only when it imports the interface, so the expectation is read from the
                # component's own imports. A function never holds event, whatever its entry says.
                want = "deny" if opt == "event" and e.get("kind") == "function" else e.get(opt, "deny")
                if want == "allow":
                    mismatch = (iface not in caps) if imports is None else (iface in imports and iface not in caps)
                else:
                    mismatch = iface in caps
                if mismatch:
                    bad.append("%s: %s=%s but capabilities are %s" % (route, opt, want, caps))
            if e.get("produces") and v.get("produces") != e["produces"]:
                bad.append("%s: produces %s" % (route, v.get("produces")))
            elif not e.get("produces") and e["module"].endswith((".js", ".py")) and v.get("produces") != "application/json":
                # A script entry that names none is declared JSON, as a deploy over HTTP declares it.
                bad.append("%s: a script entry with no produces is %s, not application/json" % (route, v.get("produces")))
            pol = get("/act/%s/policy" % route)
            ex = pol.get("execute")
            ex = [ex] if isinstance(ex, str) else ex
            if ex != [e.get("exec", "public")]:
                bad.append("%s: execute %s" % (route, ex))
            hist = get("/act/%s/history" % route)
            if hist.get("owner") != "anonymous" or "deployedBy" in hist:
                bad.append("%s: owner/deployer %s" % (route, hist))
        else:
            path = e["object"]
            obj = get("/act/" + path)
            if "__status" in obj:
                bad.append("%s entry %d: object %s is missing" % (d, i, path))
                continue
            for k, val in e.get("members", {}).items():
                if obj.get(k) != val:
                    bad.append("%s: member %s is %r, manifest says %r" % (path, k, obj.get(k), val))
            for k, f in e.get("text", {}).items():
                want = open(os.path.join(d, f), encoding="utf-8").read()
                if obj.get(k) != want:
                    bad.append("%s: member %s differs from %s" % (path, k, f))
if bad:
    print("\n".join(bad))
    sys.exit(1)
PY
repo_bundles() {
  local p="$1"; shift
  say "[$p] the repository's bundles seed what today's bootstrap seeds"
  local all="$ROOT/examples:$ROOT/docs" d missing=0
  for d in examples docs scripts/fixtures/docs; do
    [ -f "$ROOT/$d/restact-seed.json" ] && ok "[$p] $d/restact-seed.json exists" || { bad "[$p] $d/restact-seed.json is missing"; missing=1; }
  done
  [ "$missing" = 0 ] || return 0
  start_host "$all" "$@" || return 0
  local out; out="$(python3 -I "$CHECK" "http://$B" "$ROOT" "$ROOT/examples" "$ROOT/docs" 2>&1)" && ok "[$p] examples and docs match their records" || bad "[$p] bundle mismatch: ${out:0:600}"
  inlog "[$p] every seed line reports no failure" 'failed 0'
  start_host "$ROOT/scripts/fixtures/docs" "$@" || return 0
  out="$(python3 -I "$CHECK" "http://$B" "$ROOT" "$ROOT/scripts/fixtures/docs" 2>&1)" && ok "[$p] the fixture docs bundle matches its record" || bad "[$p] fixture bundle mismatch: ${out:0:600}"
}

# The isolation pass matters: a worker reads the seeded records and runs the tenant's verb after a refused seed.
say "In-process"
cells inproc
if [ "$HAVE_JS" = 1 ]; then
  signed_out inproc sowna
  signed_out inproc-atomic sownb RESTACT_CONSISTENCY=atomic-invocation
fi
create_right_seeds inproc scra
repo_bundles inproc
say "Under process isolation"
cells isolation RESTACT_ISOLATION=process
if [ "$HAVE_JS" = 1 ]; then
  signed_out isolation sownc RESTACT_ISOLATION=process
  signed_out isolation-atomic sownd RESTACT_ISOLATION=process RESTACT_CONSISTENCY=atomic-invocation
fi
create_right_seeds isolation scrc RESTACT_ISOLATION=process
repo_bundles isolation RESTACT_ISOLATION=process

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
