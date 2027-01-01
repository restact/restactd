#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Python-tier parity with the JavaScript tier: the object capability methods and the
# caller identity accessors a JavaScript verb has, a Python verb has too, with the same
# semantics.
#
# Until this suite the Python runner bridged none of `obj.path()` (feature
# `object-self-path`), `obj.query()` (`verb-object-query`), `obj.set_at_if()`
# (`object-cas`), `caller.invoker()` (`identity-invoker`) or `caller.actor()`
# (`identity-actor`): calling one raised a NameError-shaped 422. The cells below are the Python
# twins of the self-path and CAS cells of `cas-test.sh` and of `query-test.sh`, and of the invoker/actor
# checks in the conformance runner, and assert the same observable results:
#   (1) path: the CONCRETE invoked object, never the route pattern; `None` exactly when there
#       is no bound object (unbound, `object=deny`), each with a positive control; a real
#       address (feeds `get_at`/`query`/`set_at`); per frame under composition; concrete under
#       accessor dispatch and in a lifecycle hook; unchanged by `runs_as=owner`;
#   (2) query: the page shape (`objects[].path/properties/order_value`, `cursor` null when
#       exhausted), prefix scoping, ordering, predicate, keyset pagination, the sealed cursor
#       (forgery refused as `invalid-input`, a catchable error across composition), the
#       host-clamped limit, no `$`-bookkeeping in rows, and ACL parity under HS256 auth
#       (a non-owner sees neither the row nor an oracle through a predicate);
#   (3) set_at_if: create-if-absent (None and omitted expected), a matching swap, a stale swap
#       surfacing `precondition-failed` as 412 and as a catchable error, a retry-loop appender
#       that loses nothing under concurrency, at most one winner of two racing swaps;
#   (4) identity: `caller.invoker()` is `403` unless deployed `?invoker=1`, then names the real
#       caller under `runs_as=owner`; `caller.actor()` is `None` without delegation;
#   (4b) typed property values (ADR-0136, #816): a `str` is stored as text and a `dict`/`list`/`int`/
#       `float`/`bool` as typed json (the data plane shows the types, `obj.get` returns the Python
#       object), `None` as a value is refused `invalid-input` (it used to store ""), and `None` as
#       `set_at_if`'s `expected` still means absent, while a `str` expected never matches a number;
#   (5) the path, query, set_at_if and identity cells on both executor backends (in-process and
#       `RESTACT_ISOLATION=process`); the cap leg and the HS256 leg run in-process only.
#   (6) request/response: the globals in a plain verb (synthetic method; setters refused naming the
#       Python spelling and http=true, sticky when caught; request.header refused; shadowing), both backends;
#   (7) publish_ephemeral (ADR-0233): an open stream that asked gets it without an id; the refusals are catchable,
#       both backends;
# Needs the Python runner (scripts/build-py-runner.sh); RESTACT_PY_RUNNER_WASM overrides its path.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init py-parity; LOG="$RUN_DIR/host.log"
PY_RUNNER="${RESTACT_PY_RUNNER_WASM:-examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm}"
PY='Content-Type: text/x-python'
CAP=1000   # MAX_VERB_QUERY_LIMIT (host/src/wasm_exec/data.rs), as in query-test.sh

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }
exact() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; [ "$g" = "$w" ] && ok "$d" || bad "$d — wanted '$w', got '$g'"; }
# A verb reads a principal as a pairwise identifier, never the real name (ADR-0173 D4): relations, not literals.
jf() { python3 -c 'import sys,json; v=json.load(sys.stdin).get(sys.argv[1]); print("" if v is None else v)' "$1"; }
is_pw() { [[ "$2" =~ ^[A-Za-z0-9_-]{43}$ ]] && ok "$1" || bad "$1 — '$2' is not a pairwise identifier"; }
same() { [ "$2" = "$3" ] && ok "$1" || bad "$1 — '$2' vs '$3'"; }
differ() { [ "$2" != "$3" ] && ok "$1" || bad "$1 — both are '$2'"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-py-parity.XXXXXX")"
  # An authenticated host defaults to strict binding; the fixtures deploy onto absent objects.
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_PY_RUNNER_WASM="$PY_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# deploy DESC VERB KIND SRC [extra query]   (the route is URL-encoded by the caller where it has {id})
dep() { local d="$1" verb="$2" kind="$3" src="$4"; shift 4; code "$d" 201 ${AUTH[@]+"${AUTH[@]}"} -X POST -H "$PY" --data-binary "$src" "$B/act/modules?verb=$verb&kind=$kind&lang=text/x-python&$WALL$*"; }
AUTH=()

# ---- the verbs under test (Python twins of the JS ones) ----------------------
WHERE='def invoke(i):
    return {"p": obj.path()}'
ADDR='def invoke(i):
    me = obj.path()
    kids = []
    for o in obj.query(prefix=me + "/", limit=50).objects:
        kids.append(o.path)
    return {"me": me, "title": obj.get_at(me, "title"), "kids": kids}'
STAMP='def invoke(i):
    obj.set_at("witness/" + i, "saw", obj.path())
    return "ok"'
INNER='def invoke(i):
    return obj.path()'
OUTER='def invoke(i):
    return {"outer": obj.path(), "inner": compose("inner/i9:report", "")}'
HOOK='def invoke(i):
    obj.set_at("hookwitness", "saw", obj.path())
    return "ok"'

# A verb passes obj.query the host dataclass cursor it was handed (keyword arguments, snake_case);
# the HTTP input carries the options as JSON, and a JSON cursor is a plain dict of the same two members.
QH='import json
def opts(o, cur):
    return obj.query(prefix=o.get("prefix"), order_by=o.get("order_by"), descending=o.get("descending", False), predicate=o.get("predicate"), limit=o.get("limit"), cursor=cur)
def plain(p):
    rows = []
    for r in p.objects:
        rows.append({"path": r.path, "properties": r.properties, "order_value": r.order_value})
    c = p.cursor
    return {"objects": rows, "cursor": None if c is None else {"order_value": c.order_value, "path": c.path}}'
Q_ONE="$QH"'
def invoke(i):
    o = json.loads(i) if i else {}
    return plain(opts(o, o.get("cursor")))'
Q_SHAPE="$QH"'
def invoke(i):
    o = json.loads(i) if i else {}
    p = opts(o, o.get("cursor"))
    return {"n": len(p.objects), "more": p.cursor is not None}'
Q_WALK="$QH"'
def invoke(i):
    o = json.loads(i)
    cur = None
    allp = []
    guard = 0
    while True:
        p = opts(o, cur)
        for r in p.objects:
            allp.append(r.path)
        cur = p.cursor
        guard += 1
        if cur is None or guard >= 500:
            break
    uniq = len(set(allp))
    return {"n": len(allp), "uniq": uniq, "pages": guard, "first": allp[0], "last": allp[-1]}'
Q_CUR="$QH"'
def invoke(i):
    o = json.loads(i) if i else {}
    return plain(opts(o, o.get("cursor")))["cursor"]'
Q_CHILD='def invoke(i):
    return obj.query(prefix="t/rows/", limit=5, cursor={"order_value": "0004", "path": "t/rows/0004"}).objects'
Q_PARENT='def invoke(i):
    try:
        compose("q:child", i)
        return "no-error"
    except Exception as e:
        if "invalid-input" in str(e):
            return "caught:invalid-input"
        return "other:" + str(e)'

# create-if-absent when exp is null, otherwise a swap on the old value; a stale `exp` is a 412.
CAS_SWAP='import json
def invoke(i):
    p = json.loads(i)
    obj.set_at_if("cas/slot", "v", str(p["val"]), p["exp"])
    return "ok"'
# the optional fourth argument omitted means "iff absent"
CAS_OMIT='def invoke(i):
    obj.set_at_if("cas/omit", "v", i)
    return "ok"'
# a stale expectation is catchable, and names its code
CAS_CATCH='def invoke(i):
    try:
        obj.set_at_if("cas/slot", "v", "never", "stale-value")
        return "no-error"
    except Exception as e:
        return "caught:precondition-failed" if "precondition-failed" in str(e) else "other:" + str(e)'
CAS_APPEND='import json
def invoke(i):
    for k in range(50):
        prev = obj.get_at("cas/list", "items")
        lst = json.loads(prev or "[]")
        lst.append(str(i))
        try:
            obj.set_at_if("cas/list", "items", json.dumps(lst), prev)
            return "len:" + str(len(lst))
        except Exception as e:
            if "precondition-failed" not in str(e):
                raise
    raise Exception("retry exhausted")'
CAS_CONC=${CAS_APPEND//cas\/list/cas/conc}

q() { local verb="$1" input="$2"; shift 2; curl -gs -G --data-urlencode "input=$input" "$@" "$B/act/$verb"; }
qbody() { local d="$1" w="$2" verb="$3" input="$4"; shift 4; local g; g="$(q "$verb" "$input" "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
qnbody() { local d="$1" w="$2" verb="$3" input="$4"; shift 4; local g; g="$(q "$verb" "$input" "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }
qrefused() {
  local d="$1" verb="$2" input="$3"; shift 3
  local out c
  out="$(curl -gs -w '\n%{http_code}' -G --data-urlencode "input=$input" "$@" "$B/act/$verb")"
  c="${out##*$'\n'}"
  case "$out" in
    *invalid-input*) [ "$c" = 422 ] && ok "$d (422 invalid-input)" || bad "$d — wanted 422, got HTTP $c: '$out'";;
    *) bad "$d — wanted 422 invalid-input, got HTTP $c: '$out'";;
  esac
}
orderval_of() { sed -n 's/.*"order_value":"\([^"]*\)".*/\1/p'; }

concurrent_posts() {
  local route="$1" n="$2" tag="$3" i pids="" pid out
  out="$RUN_DIR/py-parity-conc.$$"
  rm -f "$out".*
  for i in $(seq 1 "$n"); do
    curl -gs -o /dev/null -w '%{http_code}' -X POST --data "$tag$i" "$B/act/$route" >"$out.$i" &
    pids="$pids $!"
  done
  for pid in $pids; do wait "$pid"; done
  for i in $(seq 1 "$n"); do printf '%s ' "$(cat "$out.$i")"; done
  rm -f "$out".*
}

path_matrix() {
  local p="$1"
  say "[$p] obj.path(): the CONCRETE invoked object, not the route pattern"
  dep "[$p] deploy sp/{id}:where" 'sp/%7Bid%7D:where' function "$WHERE"
  dep "[$p] deploy ws/{id}/pages/{id}:deep" 'ws/%7Bid%7D/pages/%7Bid%7D:deep' function "$WHERE"
  dep "[$p] deploy :rootless (unbound)" ':rootless' function "$WHERE"
  dep "[$p] deploy sp/{id}:nogrant (object=deny)" 'sp/%7Bid%7D:nogrant' function "$WHERE" '&object=deny'
  exact "[$p] sp/a1 reads sp/a1" '{"p":"sp/a1"}' "$B/act/sp/a1:where"
  exact "[$p] sp/b2 reads sp/b2" '{"p":"sp/b2"}' "$B/act/sp/b2:where"
  nbody "[$p] the {id} pattern never surfaces" '{id}' "$B/act/sp/a1:where"
  exact "[$p] a multi-segment pattern resolves whole" '{"p":"ws/w1/pages/p3"}' "$B/act/ws/w1/pages/p3:deep"
  exact "[$p] an unbound verb reads null" '{"p":null}' "$B/act/:rootless"
  exact "[$p] object=deny reads null (deny-by-default)" '{"p":null}' "$B/act/sp/a1:nogrant"
  exact "[$p] control: bound + granted reads a path" '{"p":"sp/a1"}' "$B/act/sp/a1:where"

  say "[$p] the returned string is a real ADDRESS (get_at / query / set_at)"
  code "[$p] seed note/n1"           201 -X PUT -H 'Content-Type: application/json' --data '{"title":"hello"}' "$B/act/note/n1"
  code "[$p] seed note/n1/blocks/b1" 201 -X PUT -H 'Content-Type: application/json' --data '{"text":"one"}' "$B/act/note/n1/blocks/b1"
  code "[$p] seed note/n1/blocks/b2" 201 -X PUT -H 'Content-Type: application/json' --data '{"text":"two"}' "$B/act/note/n1/blocks/b2"
  dep "[$p] deploy note/{id}:addr" 'note/%7Bid%7D:addr' function "$ADDR"
  body "[$p] get_at(self) reads the bound object's own property" '"title":"hello"' "$B/act/note/n1:addr"
  body "[$p] query(self + \"/\") scopes the subtree" '"note/n1/blocks/b1"' "$B/act/note/n1:addr"
  body "[$p] ...both children"                      '"note/n1/blocks/b2"' "$B/act/note/n1:addr"
  dep "[$p] deploy sp/{id}:stamp (action)" 'sp/%7Bid%7D:stamp' action "$STAMP"
  code "[$p] invoke sp/c3:stamp" 200 -X POST -H 'Content-Type: text/plain' --data 'w1' "$B/act/sp/c3:stamp"
  body "[$p] the action wrote its own concrete path" '"saw":"sp/c3"' "$B/act/witness/w1"

  say "[$p] per FRAME under composition"
  dep "[$p] deploy inner/{id}:report" 'inner/%7Bid%7D:report' function "$INNER"
  dep "[$p] deploy outer/{id}:both"   'outer/%7Bid%7D:both'   function "$OUTER" '&calls=inner/i9:report'
  exact "[$p] each frame reports its own bound object" '{"outer":"outer/o7","inner":"inner/i9"}' "$B/act/outer/o7:both"

  say "[$p] accessor dispatch and lifecycle hooks see the concrete object"
  dep "[$p] deploy acc/{id}:get" 'acc/%7Bid%7D:get' function "$WHERE"
  exact "[$p] GET /act/acc/x1 dispatches and reads acc/x1" '{"p":"acc/x1"}' "$B/act/acc/x1"
  dep "[$p] deploy hk/{id}:onCreate" 'hk/%7Bid%7D:onCreate' action "$HOOK"
  code "[$p] PUT hk/z1 (fires onCreate)" 201 -X PUT -H 'Content-Type: application/json' --data '{"v":"1"}' "$B/act/hk/z1"
  body "[$p] the hook saw hk/z1" '"saw":"hk/z1"' "$B/act/hookwitness"
}

query_matrix() {
  local p="$1" i k s cur ov
  say "[$p] obj.query(): page shape, scoping, ordering, predicate"
  dep "[$p] deploy q:one"   'q:one'   function "$Q_ONE"
  dep "[$p] deploy q:shape" 'q:shape' function "$Q_SHAPE"
  dep "[$p] deploy q:walk"  'q:walk'  function "$Q_WALK"
  for i in $(seq 0 11); do
    k="$(printf '%04d' "$i")"
    case $((i % 3)) in 0) s=A;; 1) s=B;; *) s=C;; esac
    curl -gs -o /dev/null -X PUT -H 'Content-Type: application/json' --data "{\"ord\":\"$k\",\"slot\":\"$s\"}" ${AUTH[@]+"${AUTH[@]}"} "$B/act/t/rows/$k"
  done
  qbody  "[$p] rows come back under the prefix"  '"path":"t/rows/0000"' q:one '{"prefix":"t/rows/","limit":50}'
  qbody  "[$p] with their property maps"         '"slot":"A"'           q:one '{"prefix":"t/rows/","limit":50}'
  qbody  "[$p] and the ordering value"           '"order_value"'         q:one '{"prefix":"t/rows/","limit":50}'
  qbody  "[$p] exhausted page has cursor null"   '"cursor":null'        q:one '{"prefix":"t/rows/","limit":50}'
  qnbody "[$p] no \$owner in a row's properties"  '$owner'              q:one '{"prefix":"t/rows/","limit":50}'
  qnbody "[$p] no \$policy in a row's properties" '$policy'             q:one '{"prefix":"t/rows/","limit":50}'
  code "[$p] seed a sibling tree" 201 -X PUT -H 'Content-Type: application/json' --data '{"ord":"9999"}' "$B/act/other/1"
  qnbody "[$p] prefix excludes siblings" 'other/1' q:one '{"prefix":"t/rows/","limit":50}'
  qbody "[$p] ascending starts at 0000"  '{"n":12,"uniq":12,"pages":1,"first":"t/rows/0000","last":"t/rows/0011"}' q:walk '{"prefix":"t/rows/","order_by":"ord","limit":50}'
  qbody "[$p] descending reverses"       '"first":"t/rows/0011","last":"t/rows/0000"' q:walk '{"prefix":"t/rows/","order_by":"ord","descending":true,"limit":50}'
  qbody "[$p] predicate keeps slot=A only" '{"n":4,"uniq":4,"pages":1,"first":"t/rows/0000","last":"t/rows/0009"}' q:walk '{"prefix":"t/rows/","order_by":"ord","predicate":{"key":"slot","value":"A"},"limit":50}'
  qbody "[$p] a predicate matching nothing is empty" '"objects":[]' q:one '{"prefix":"t/rows/","predicate":{"key":"slot","value":"ZZ"},"limit":50}'
  say "[$p] keyset pagination and the sealed cursor"
  qbody "[$p] pages of 5 cover 12 rows" '{"n":12,"uniq":12,"pages":3,' q:walk '{"prefix":"t/rows/","order_by":"ord","limit":5}'
  qbody "[$p] pages of 1 cover 12 rows" '{"n":12,"uniq":12,"pages":12,' q:walk '{"prefix":"t/rows/","order_by":"ord","limit":1}'
  dep "[$p] deploy q:cur"    'q:cur'    function "$Q_CUR"
  dep "[$p] deploy q:child"  'q:child'  function "$Q_CHILD"
  dep "[$p] deploy q:parent" 'q:parent' function "$Q_PARENT" '&calls=q:child'
  dep "[$p] deploy q:nogrant (object=deny)" 'q:nogrant' function "$Q_ONE" '&object=deny'
  cur="$(q q:cur '{"prefix":"t/rows/","limit":5}')"
  case "$cur" in *'"path":""'*) ok "[$p] cursor.path is empty";; *) bad "[$p] cursor.path must be \"\", got '$cur'";; esac
  case "$cur" in *t/rows/*) bad "[$p] cursor.order_value leaks a row path: '$cur'";; *) ok "[$p] cursor.order_value names no row";; esac
  qrefused "[$p] a forged cursor (the plain shape)" q:one '{"prefix":"t/rows/","limit":5,"cursor":{"order_value":"0004","path":"t/rows/0004"}}'
  ov="$(printf '%s' "$cur" | orderval_of)"
  qrefused "[$p] a real order value with a path set" q:one "{\"prefix\":\"t/rows/\",\"limit\":5,\"cursor\":{\"order_value\":\"$ov\",\"path\":\"x\"}}"
  qrefused "[$p] an empty cursor" q:one '{"prefix":"t/rows/","limit":5,"cursor":{"order_value":"","path":""}}'
  cur="$(q q:cur '{"prefix":"t/rows/","order_by":"ord","limit":5}')"
  qbody  "[$p] invocation 2 continues at row 5" 't/rows/0005' q:one "{\"prefix\":\"t/rows/\",\"order_by\":\"ord\",\"limit\":5,\"cursor\":$cur}"
  qnbody "[$p] without repeating row 4"         't/rows/0004' q:one "{\"prefix\":\"t/rows/\",\"order_by\":\"ord\",\"limit\":5,\"cursor\":$cur}"
  body "[$p] parent catches the child's refusal" 'caught:invalid-input' -G --data-urlencode 'input={}' "$B/act/q:parent"
  qbody "[$p] no grant: an empty page" '"objects":[]' q:nogrant '{"prefix":"t/rows/","cursor":{"order_value":"garbage","path":"x"}}'
  qbody "[$p] no grant: and no cursor" '"cursor":null' q:nogrant '{"prefix":"t/rows/","cursor":{"order_value":"garbage","path":"x"}}'
}

# obj.query_select() (verb-object-query-select): query's options and a list of names. Each page is held against
# query's for the same options. QS passes every argument by position, QSK by keyword.
QS="$QH"'
def invoke(i):
    o = json.loads(i)
    return plain(obj.query_select(o.get("prefix"), o["properties"], o.get("order_by"), o.get("descending", False), o.get("predicate"), o.get("limit"), o.get("cursor")))'
QSK="$QH"'
def invoke(i):
    o = json.loads(i)
    return plain(obj.query_select(cursor=o.get("cursor"), limit=o.get("limit"), predicate=o.get("predicate"), descending=o.get("descending", False), order_by=o.get("order_by"), properties=o["properties"], prefix=o.get("prefix")))'
QS_BAD='def t(f):
    try:
        f()
        return "ok"
    except Exception as e:
        return "invalid-input" if "invalid-input" in str(e) else "other:" + str(e)[:60]
def invoke(i):
    return {
        "no_properties": t(lambda: obj.query_select("sel/")),
        "no_prefix": t(lambda: obj.query_select(properties=["name"])),
        "none_properties": t(lambda: obj.query_select("sel/", None)),
        "string_properties": t(lambda: obj.query_select("sel/", "name")),
        "int_name": t(lambda: obj.query_select("sel/", ["name", 1])),
        "unknown_kwarg": t(lambda: obj.query_select("sel/", [], orderBy="x")),
        "too_many": t(lambda: obj.query_select("sel/", [], None, False, None, 1, None, 7)),
        "twice": t(lambda: obj.query_select("sel/", [], properties=[])),
    }'

sel_page() { jq -cS '{objects, more: (.cursor != null)}'; }
sel_keep() { jq -cS --argjson k "$1" '{objects: [.objects[] | .properties |= with_entries(select(.key as $n | $k | index($n)))], more: (.cursor != null)}'; }
# sel_same DESC OPTIONS NAMES: both call forms of query_select are query with OPTIONS, cut down to NAMES.
sel_same() {
  local d="$1" opts="$2" names="$3" want got form
  want="$(q q:one "$opts" | sel_keep "$names" 2>/dev/null)"
  for form in qs:pos qs:kw; do
    got="$(q "$form" "$(jq -c --argjson k "$names" '. + {properties: $k}' <<<"$opts")")"
    if [ -n "$want" ] && [ "$(printf '%s' "$got" | sel_page 2>/dev/null)" = "$want" ]; then ok "$d ($form)"; else bad "$d ($form) — wanted '$want', got '$got'"; fi
  done
}
select_matrix() {
  local p="$1" i=0 row all got form cur qcur want k out
  say "[$p] obj.query_select(): every option, by position and by keyword"
  body "[$p] discovery advertises verb-object-query-select" '"verb-object-query-select"' "$B/.well-known/restact"
  dep "[$p] deploy qs:pos" 'qs:pos' function "$QS"
  dep "[$p] deploy qs:kw"  'qs:kw'  function "$QSK"
  for row in 'c g' 'e h' 'a g' 'd g' 'b h'; do
    i=$((i+1))
    code "[$p] seed sel/$i" 201 -X PUT -H 'Content-Type: application/json' --data "{\"rk\":\"${row% *}\",\"grp\":\"${row#* }\",\"name\":\"n$i\",\"extra\":\"x$i\"}" "$B/act/sel/$i"
  done
  all='{"prefix":"sel/","limit":50}'
  qbody "[$p] control: query carries every property" '"extra":"x1"' q:one "$all"
  sel_same "[$p] query_select: prefix and one name" "$all" '["name"]'
  sel_same "[$p] query_select: two names" "$all" '["name","extra"]'
  sel_same "[$p] query_select: order_by a name not selected" '{"prefix":"sel/","order_by":"rk","limit":50}' '["name"]'
  sel_same "[$p] query_select: a prefix of None is the whole store, as in query" '{"order_by":"rk","limit":50}' '["name"]'
  sel_same "[$p] query_select: descending" '{"prefix":"sel/","order_by":"rk","descending":true,"limit":50}' '["name"]'
  sel_same "[$p] query_select: predicate on a name not selected" '{"prefix":"sel/","predicate":{"key":"grp","value":"g"},"limit":50}' '["name"]'
  sel_same "[$p] query_select: limit" '{"prefix":"sel/","order_by":"rk","limit":2}' '["name"]'
  sel_same "[$p] query_select: a name set nowhere is left out" "$all" '["name","nosuch"]'
  sel_same "[$p] query_select: the empty list selects nothing" '{"prefix":"sel/","order_by":"rk","limit":50}' '[]'
  for form in qs:pos qs:kw; do
    got="$(q "$form" '{"prefix":"sel/","properties":["name"],"order_by":"rk","descending":true,"predicate":{"key":"grp","value":"g"},"limit":2}' | jq -r '[.objects[].path] | join(",")' 2>/dev/null)"
    same "[$p] query_select: every option at once ($form)" "$got" 'sel/4,sel/1'
    got="$(q "$form" '{"prefix":"sel/","properties":[],"limit":50}' | jq -c '[.objects[].properties] | unique' 2>/dev/null)"
    same "[$p] query_select: each row of the empty list has no property ($form)" "$got" '[{}]'
    cur="$(q "$form" '{"prefix":"sel/","properties":["name"],"order_by":"rk","limit":2}' | jq -c .cursor 2>/dev/null)"
    qcur="$(q q:one '{"prefix":"sel/","order_by":"rk","limit":2}' | jq -c .cursor 2>/dev/null)"
    want="$(q q:one "{\"prefix\":\"sel/\",\"order_by\":\"rk\",\"limit\":2,\"cursor\":${qcur:-null}}" | sel_keep '["grp"]' 2>/dev/null)"
    got="$(q "$form" "{\"prefix\":\"sel/\",\"properties\":[\"grp\"],\"order_by\":\"rk\",\"limit\":2,\"cursor\":${cur:-null}}")"
    if [ -n "$want" ] && [ "$cur" != null ] && [ "$(printf '%s' "$got" | sel_page 2>/dev/null)" = "$want" ]; then
      ok "[$p] query_select: the cursor continues, with another selection ($form)"
    else
      bad "[$p] query_select: the next page ($form) — wanted '$want', got '$got'"
    fi
  done
  dep "[$p] deploy qs:bad" 'qs:bad' action "$QS_BAD"
  out="$(curl -gs -X POST --data x "$B/act/qs:bad")"
  for k in no_properties no_prefix none_properties string_properties int_name unknown_kwarg too_many twice; do
    case "$out" in *"\"$k\":\"invalid-input\""*) ok "[$p] query_select $k is invalid-input";; *) bad "[$p] query_select $k — got '$out'";; esac
  done
  # The host ends the invocation for this one, so the verb cannot catch it.
  qbody "[$p] query_select with more than 1024 names is invalid-input" '"restact_code":"invalid-input"' qs:pos "$(jq -cn '{prefix:"sel/",properties:[range(1025)|"n\(.)"]}')"
}

cap_leg() {
  say "[cap] seed $((CAP + 5)) objects (the cap is $CAP)"
  seq -f 'big/%04g' 0 $((CAP + 4)) | xargs -P 8 -I{} curl -gs -o /dev/null -X PUT -H 'Content-Type: application/json' --data '{"v":"x"}' "$B/act/{}"
  qbody "[cap] chunked walk covers all $((CAP + 5))" "{\"n\":$((CAP + 5)),\"uniq\":$((CAP + 5))," q:walk '{"prefix":"big/","limit":400}'
  qbody "[cap] limit 0 yields the cap + a cursor"     "{\"n\":$CAP,\"more\":true}" q:shape '{"prefix":"big/","limit":0}'
  qbody "[cap] an absurd limit clamps to the cap"     "{\"n\":$CAP,\"more\":true}" q:shape '{"prefix":"big/","limit":100000}'
  qbody "[cap] an omitted limit clamps to the cap"    "{\"n\":$CAP,\"more\":true}" q:shape '{"prefix":"big/"}'
  qbody "[cap] a within-cap limit is honored exactly" '{"n":250,"more":true}'      q:shape '{"prefix":"big/","limit":250}'
}

# Argument validation by the trusted runner: a malformed obj.query / obj.set_at_if call is a
# catchable `invalid-input` (422 when uncaught); a stale swap is 412; a swap from a function is 403.
VAL_CATCH='def t(f):
    try:
        f()
        return "ok"
    except Exception as e:
        return "invalid-input" if "invalid-input" in str(e) else "other:" + str(e)[:60]
def invoke(i):
    return {
        "limit_neg": t(lambda: obj.query(limit=-1)),
        "limit_str": t(lambda: obj.query(limit="5")),
        "descending_int": t(lambda: obj.query(descending=1)),
        "prefix_int": t(lambda: obj.query(prefix=5)),
        "predicate_str": t(lambda: obj.query(predicate="a=b")),
        "predicate_missing": t(lambda: obj.query(predicate={"key": "a"})),
        "cursor_int": t(lambda: obj.query(cursor=5)),
        "cursor_missing": t(lambda: obj.query(cursor={"order_value": "x"})),
        "unknown_kwarg": t(lambda: obj.query(orderBy="x")),
        "too_many": t(lambda: obj.query("a", None, False, None, 1, None, 7)),
        "twice": t(lambda: obj.query("a", prefix="b")),
        "cas_noargs": t(lambda: obj.set_at_if()),
        "cas_bad_kwarg": t(lambda: obj.set_at_if("val/a", "n", "v", bogus=1)),
        "get_none": t(lambda: obj.get(None)),
        "get_noargs": t(lambda: obj.get()),
        "get_at_int": t(lambda: obj.get_at(1, "k")),
        "get_at_one": t(lambda: obj.get_at("val/a")),
        "set_no_value": t(lambda: obj.set("k")),
        "set_extra": t(lambda: obj.set("k", "v", "x")),
        "set_at_no_value": t(lambda: obj.set_at("val/a", "n")),
        "get_bytes_at_none": t(lambda: obj.get_bytes_at(None)),
        "shape_at_int": t(lambda: obj.shape_at(1)),
        "path_extra": t(lambda: obj.path(1)),
        "claim_none": t(lambda: caller.claim(None)),
        "claim_int": t(lambda: caller.claim(1)),
        "subject_extra": t(lambda: caller.subject(1)),
        "compose_none": t(lambda: compose(None)),
        "compose_input_int": t(lambda: compose("v", 1)),
        "publish_data_int": t(lambda: publish("t", "n", 1)),
        "publish_data_none": t(lambda: publish("t", "n", None)),
        "publish_extra": t(lambda: publish("t", "n", "{}", "x")),
        "publish_bogus_kwarg": t(lambda: publish("t", "n", bogus=1)),
        "ephemeral_data_int": t(lambda: publish_ephemeral("t", "n", 1)),
        "ephemeral_data_none": t(lambda: publish_ephemeral("t", "n", None)),
        "ephemeral_extra": t(lambda: publish_ephemeral("t", "n", "{}", "x")),
        "ephemeral_bogus_kwarg": t(lambda: publish_ephemeral("t", "n", bogus=1)),
    }'
# A method name on the wrong receiver is an AttributeError, never another receiver's method.
VAL_RECV='def t(f):
    try:
        f()
        return "ran"
    except AttributeError:
        return "attribute-error"
    except Exception as e:
        return "other:" + str(e)[:60]
def invoke(i):
    return {
        "caller_get": t(lambda: caller.get("a")),
        "caller_set": t(lambda: caller.set("k", "v")),
        "obj_subject": t(lambda: obj.subject()),
        "obj_claim": t(lambda: obj.claim("a")),
        "shape_get": t(lambda: obj.shape().get("a")),
        "shape_set": t(lambda: obj.shape().set("k", "v")),
        "page_get": t(lambda: obj.query(limit=1).get("a")),
        "page_subject": t(lambda: obj.query(limit=1).subject()),
        "caller_obj": t(lambda: caller.obj),
        "obj_caller": t(lambda: obj.caller),
    }'
# The keyword forms (the WIT parameter names) work for the methods that take strings.
VAL_KW='def invoke(i):
    obj.set(name="kw", value="v")
    c = caller.claim(name="sub")
    return {
        "set_get": "ok" if obj.get(name="kw") == "v" else "wrong",
        "claim_kw": "ok" if c is None or isinstance(c, str) else "wrong",
    }'
VAL_UNCAUGHT='def invoke(i):
    return obj.query(limit=-1)'
VAL_STALE='def invoke(i):
    obj.set_at_if("val/z", "n", "v", "never-written")
    return "ok"'
VAL_FNCAS='def invoke(i):
    obj.set_at_if("val/f", "n", "v")
    return "ok"'


# ---- typed property values (ADR-0136, #816) --------------------------------------------------------
# One verb drives the cells. Input: {"op":..,"k":..,"v":..,"path":..,"exp":..}. `kind` avoids type().__name__.
PT='import json
def kind(v):
    if v is None: return "none"
    if isinstance(v, bool): return "bool"
    if isinstance(v, int): return "int"
    if isinstance(v, float): return "float"
    if isinstance(v, str): return "str"
    if isinstance(v, list): return "list"
    return "dict"
def invoke(i):
    o = json.loads(i)
    op = o["op"]
    if op == "get":
        v = obj.get(o["k"])
        return {"t": kind(v), "v": v}
    if op == "set":
        obj.set(o["k"], o["v"])
        return "ok"
    if op == "setnone":
        obj.set(o["k"], None)
        return "ok"
    if op == "cas":
        obj.set_at_if(o["path"], o["k"], o["v"], o.get("exp"))
        return "ok"
    return "?"'

# The ceiling cells' verb: {"k":..,"n":..} sets a list of n small dicts (it needs more fuel than the default).
PBIG='import json
def invoke(i):
    o = json.loads(i)
    obj.set(o["k"], [{"a": 0}] * o["n"])
    return "ok"'

typed_matrix() {
  local p="$1" g g2
  say "[$p] typed property values: str -> text, everything else -> json, None refused"
  dep "[$p] deploy pty/{id}:t" 'pty/%7Bid%7D:t' action "$PT"
  code "[$p] seed pty/1" 201 -X PUT -H 'Content-Type: application/json' --data '{"n":5,"f":1.5,"s":"abc","sn":"5","b":true,"l":[1,2],"d":{"a":[1]},"z":{"z":1,"a":2}}' "$B/act/pty/1"
  py() { curl -gs -X POST --data "$1" "$B/act/pty/1:t"; }
  pyx() { local d="$1" w="$2" in="$3" g; g="$(py "$in")"; [ "$g" = "$w" ] && ok "$d" || bad "$d — wanted '$w', got '$g'"; }
  pyc() { code "$1" "$2" -X POST --data "$3" "$B/act/pty/1:t"; }
  pyx "[$p] obj.get of a stored int is an int"        '{"t":"int","v":5}'        '{"op":"get","k":"n"}'
  pyx "[$p] obj.get of a stored float is a float"     '{"t":"float","v":1.5}'    '{"op":"get","k":"f"}'
  pyx "[$p] obj.get of a stored string is a str"      '{"t":"str","v":"abc"}'    '{"op":"get","k":"s"}'
  pyx "[$p] obj.get of the string \"5\" stays a str"  '{"t":"str","v":"5"}'      '{"op":"get","k":"sn"}'
  pyx "[$p] obj.get of a stored bool is a bool"       '{"t":"bool","v":true}'    '{"op":"get","k":"b"}'
  pyx "[$p] obj.get of a stored list is a list"       '{"t":"list","v":[1,2]}'   '{"op":"get","k":"l"}'
  pyx "[$p] obj.get of a stored object is a dict"     '{"t":"dict","v":{"a":[1]}}' '{"op":"get","k":"d"}'
  pyx "[$p] obj.get of an absent member is None"      '{"t":"none","v":null}'    '{"op":"get","k":"nope"}'
  pyx "[$p] obj.set(k, 5) is ok"                      'ok' '{"op":"set","k":"n2","v":5}'
  body "[$p] and the data plane shows the int, not \"\" or \"5\"" '"n2":5' "$B/act/pty/1"
  pyx "[$p] obj.set(k, 2.5) is ok"                    'ok' '{"op":"set","k":"f2","v":2.5}'
  body "[$p] and the data plane shows the float"      '"f2":2.5' "$B/act/pty/1"
  pyx "[$p] obj.set(k, True) is ok"                   'ok' '{"op":"set","k":"b2","v":true}'
  body "[$p] and the data plane shows the bool"       '"b2":true' "$B/act/pty/1"
  pyx "[$p] obj.set(k, [1, 2]) is ok"                 'ok' '{"op":"set","k":"l2","v":[1,2]}'
  body "[$p] and the data plane shows the list"       '"l2":[1,2]' "$B/act/pty/1"
  pyx "[$p] obj.set(k, {\"a\": [1]}) is ok"           'ok' '{"op":"set","k":"d2","v":{"a":[1]}}'
  body "[$p] and the data plane shows the dict"       '"d2":{"a":[1]}' "$B/act/pty/1"
  pyx "[$p] obj.set(k, \"5\") is ok"                  'ok' '{"op":"set","k":"s2","v":"5"}'
  body "[$p] and the data plane shows a quoted string" '"s2":"5"' "$B/act/pty/1"
  pyc "[$p] obj.set(k, None) is refused 422"          422 '{"op":"setnone","k":"nn"}'
  body "[$p] and it names invalid-input"              'invalid-input' -X POST --data '{"op":"setnone","k":"nn"}' "$B/act/pty/1:t"
  nbody "[$p] and nothing was stored under it (it used to store \"\")" '"nn"' "$B/act/pty/1"
  pyx "[$p] set_at_if with a dict expected matches canonically (reordered keys)" 'ok' '{"op":"cas","path":"pty/1","k":"z","v":{"w":0},"exp":{"a":2,"z":1}}'
  body "[$p] and the swap landed"                     '"z":{"w":0}' "$B/act/pty/1"
  pyc "[$p] set_at_if with the str \"5\" never matches the int 5 (412)" 412 '{"op":"cas","path":"pty/1","k":"n","v":6,"exp":"5"}'
  pyx "[$p] set_at_if with the int 5 matches the int 5" 'ok' '{"op":"cas","path":"pty/1","k":"n","v":6,"exp":5}'
  body "[$p] and the int landed"                      '"n":6' "$B/act/pty/1"
  pyc "[$p] set_at_if with an int expected never matches the str \"abc\" (412)" 412 '{"op":"cas","path":"pty/1","k":"s","v":"x","exp":5}'
  pyx "[$p] set_at_if expected=None on an absent member creates it (None means absent)" 'ok' '{"op":"cas","path":"pty/1","k":"fresh","v":1}'
  body "[$p] and it is typed"                         '"fresh":1' "$B/act/pty/1"
  pyc "[$p] set_at_if expected=None on a present member is 412" 412 '{"op":"cas","path":"pty/1","k":"n","v":9}'

  # The properties of one object count together against its parsed-size cap: two obj.set of 22000 objects each leave
  # the second refused 413 and not stored. Controls: the first fits, and 12000 plus 6000 stays under the cap.
  dep "[$p] deploy pty/{id}:big with extra fuel" 'pty/%7Bid%7D:big' action "$PBIG" '&fuel=50000000000'
  code "[$p] seed pty/32" 201 -X PUT -H 'Content-Type: application/json' --data '{"x":"1"}' "$B/act/pty/32"
  code "[$p] seed pty/33" 201 -X PUT -H 'Content-Type: application/json' --data '{"x":"1"}' "$B/act/pty/33"
  big() { curl -gs -w '\n%{http_code}' -X POST --data "$2" "$B/act/$1:big"; }
  g="$(big pty/32 '{"k":"ta","n":22000}')"
  case "$g" in ok*) ok "[$p] obj.set of 22000 objects fits";; *) bad "[$p] obj.set of 22000 objects wanted ok, got '${g:0:300}'";; esac
  g="$(big pty/32 '{"k":"tb","n":22000}')"
  case "$g" in *$'\n'413) ok "[$p] a second 22000 objects on the same object is refused";; *) bad "[$p] the second 22000 objects wanted 413, got '${g:0:300}'";; esac
  nbody "[$p] and the refused second property was not stored" '"tb"' "$B/act/pty/32"
  g="$(big pty/33 '{"k":"ta","n":12000}')"; g2="$(big pty/33 '{"k":"tb","n":6000}')"
  case "$g$g2" in ok*ok*) ok "[$p] control: 12000 plus 6000 objects stay under the cap";; *) bad "[$p] control: wanted ok and ok, got '${g:0:100}' '${g2:0:100}'";; esac
}

# Every argument of obj.remove_at_if: positional, by keyword and left out.
RMIF='import json
def invoke(i):
    o = json.loads(i)
    p = o["path"]
    try:
        if o["op"] == "kw":
            obj.remove_at_if(compare=o.get("compare"), expected=o.get("exp"), name=o["k"], path=p)
        elif o["op"] == "omit":
            obj.remove_at_if(p, o["k"])
        else:
            obj.remove_at_if(p, o["k"], o.get("exp"), o.get("compare"))
        return "ok"
    except Exception as e:
        return str(e)'

remove_if_matrix() {
  local p="$1" r="rmif/$1"
  say "[$p] obj.remove_at_if(): match, difference, typed values, compare, absent object"
  dep "[$p] deploy rmif:run" 'rmif:run' action "$RMIF"
  code "[$p] seed $r" 201 -X PUT -H 'Content-Type: application/json' --data '{"n":5,"s":"5","d":{"a":2,"z":1},"owner":"ann","k":"v","other":"o"}' "$B/act/$r"
  rm_is() { # rm_is DESC WANT OP NAME [MEMBERS]
    local d="$1" w="$2" g
    g="$(curl -gs -X POST --data "{\"path\":\"$r\",\"op\":\"$3\",\"k\":\"$4\"${5:-}}" "$B/act/rmif:run")"
    case "$g" in *"$w"*) ok "$d";; *) bad "$d: wanted '$w', got '$g'";; esac
  }
  rm_is "[$p] the str \"5\" never matches the int 5" precondition-failed pos n ',"exp":"5"'
  rm_is "[$p] the int 5 never matches the str \"5\"" precondition-failed pos s ',"exp":5'
  rm_is "[$p] omitted expected does not match a set property" precondition-failed omit k
  body "[$p] the refused removals left the int" '"n":5' "$B/act/$r"
  rm_is "[$p] the int matches the int" ok pos n ',"exp":5'
  nbody "[$p] and it is removed" '"n":' "$B/act/$r"
  rm_is "[$p] a dict matches canonically (reordered keys)" ok pos d ',"exp":{"z":1,"a":2}'
  nbody "[$p] and the dict is removed" '"d":' "$B/act/$r"
  rm_is "[$p] a differing compared property" precondition-failed kw k ',"exp":"bob","compare":"owner"'
  rm_is "[$p] every argument by keyword" ok kw k ',"exp":"ann","compare":"owner"'
  nbody "[$p] the keyword call removed the name" '"k":' "$B/act/$r"
  body "[$p] and left the compared property" '"owner":"ann"' "$B/act/$r"
  rm_is "[$p] omitted expected matches a property that is not set" ok omit k
  body "[$p] the other properties stand" '"other":"o"' "$B/act/$r"
  r="rmif/$p-gone"
  rm_is "[$p] an absent object is not-found" not-found omit k
  code "[$p] and is not created" 404 "$B/act/$r"
}

# publish_ephemeral (ADR-0233): what each call answers, in the input's order.
EPH='import json

def t(f):
    try:
        f()
        return "ok"
    except Exception as e:
        for c in ("forbidden-side-effect", "forbidden", "invalid-input", "payload-too-large"):
            if c in str(e):
                return c
        return "other:" + str(e)[:60]

def invoke(i):
    return ",".join([
        t(lambda: publish_ephemeral("pe/t", "gap", "{}")),
        t(lambda: publish_ephemeral("pe/t", "pe-list", "[]")),
        t(lambda: publish_ephemeral("pe/t", "pe-big", json.dumps({"m": "x" * 4096}))),
        t(lambda: publish_ephemeral("pe/t", "pe-data", json.dumps({"m": "text"}))),
        t(lambda: publish_ephemeral("pe/t", "pe-bare")),
        t(lambda: publish_ephemeral(topic="pe/t", name="pe-kw", data="{}")),
    ])'
ephemeral_matrix() {
  local p="$1" live="$RUN_DIR/ephemeral-$1" sp n out
  say "[$p] publish_ephemeral reaches an open stream that asked, without an id"
  body "[$p] discovery advertises ephemeral-events" ephemeral-events "$B/.well-known/restact"
  code "[$p] create pe/t" 201 -X PUT -H 'Content-Type: application/json' --data '{"k":"v"}' "$B/act/pe/t"
  dep "[$p] deploy pe:send" 'pe:send' action "$EPH" '&event=allow'
  dep "[$p] deploy pe:fn" 'pe:fn' function "$EPH" '&event=allow'
  curl -gsN --max-time 60 -D "$live.hdr" -H 'Accept: text/event-stream' "$B/act/pe/t?ephemeral=1" >"$live" 2>/dev/null &
  sp=$!
  # The response head is sent once the stream is subscribed.
  for _ in $(seq 1 100); do grep -q '^HTTP/' "$live.hdr" 2>/dev/null && break; sleep 0.1; done
  n="$(printf 'forbidden-side-effect,%.0s' 1 2 3 4 5 6)"; n="${n%,}"
  exact "[$p] a function may send none" "$n" "$B/act/pe:fn"
  exact "[$p] the refusals are catchable, the rest are sent" 'forbidden,invalid-input,payload-too-large,ok,ok,ok' -X POST --data x "$B/act/pe:send"
  for _ in $(seq 1 100); do grep -q 'event: pe-kw' "$live" && break; sleep 0.1; done
  sleep 0.1; kill "$sp" 2>/dev/null; wait "$sp" 2>/dev/null
  out="$(cat "$live")"
  for n in pe-data pe-bare pe-kw; do
    case "$out" in *"event: $n"*) ok "[$p] $n arrives";; *) bad "[$p] $n did not arrive: $out";; esac
  done
  [ "$(grep -c 'event: pe-data' "$live")" = 1 ] && ok "[$p] once, from the action only" || bad "[$p] pe-data arrived $(grep -c 'event: pe-data' "$live") times"
  case "$out" in *'"m": "text"'*) ok "[$p] with its data";; *) bad "[$p] its data is not in: $out";; esac
  # The stream also replays stored events, which do have an id.
  n="$(awk 'BEGIN { RS = "" } /(^|\n)event: pe-/ { f++; if (/(^|\n)id:/) i++ } END { print f + 0, i + 0 }' "$live")"
  [ "$n" = '3 0' ] && ok "[$p] no ephemeral frame has an id" || bad "[$p] wanted 3 ephemeral frames and 0 with an id, got '$n': $out"
  case "$out" in *pe-big*|*pe-list*|*'event: gap'*) bad "[$p] a refused event was sent";; *'event: pe-kw'*) ok "[$p] no refused event was sent";; *) bad "[$p] no later event, so the absence shows nothing";; esac
}

validation_matrix() {
  local p="$1" k out
  say "[$p] argument validation: malformed calls are invalid-input, stale swap 412, function swap 403"
  dep "[$p] deploy val:catch"    'val:catch'    action   "$VAL_CATCH"
  dep "[$p] deploy val:recv"     'val:recv'     action   "$VAL_RECV"
  dep "[$p] deploy val:kw"       'val:kw'       action   "$VAL_KW"
  dep "[$p] deploy val:uncaught" 'val:uncaught' function "$VAL_UNCAUGHT"
  dep "[$p] deploy val:stale"    'val:stale'    action   "$VAL_STALE"
  dep "[$p] deploy val:fncas"    'val:fncas'    function "$VAL_FNCAS"
  out="$(curl -gs -X POST --data x "$B/act/val:catch")"
  for k in limit_neg limit_str descending_int prefix_int predicate_str predicate_missing cursor_int cursor_missing \
           unknown_kwarg too_many twice cas_noargs cas_bad_kwarg \
           get_none get_noargs get_at_int get_at_one set_no_value set_extra set_at_no_value \
           get_bytes_at_none shape_at_int path_extra claim_none claim_int subject_extra \
           compose_none compose_input_int publish_data_int publish_data_none publish_extra publish_bogus_kwarg \
           ephemeral_data_int ephemeral_data_none ephemeral_extra ephemeral_bogus_kwarg; do
    case "$out" in *"\"$k\":\"invalid-input\""*) ok "[$p] malformed $k is a catchable invalid-input";; *) bad "[$p] malformed $k — got '$out'";; esac
  done
  out="$(curl -gs -X POST --data x "$B/act/val:recv")"
  for k in caller_get caller_set obj_subject obj_claim shape_get shape_set page_get page_subject caller_obj obj_caller; do
    case "$out" in *"\"$k\":\"attribute-error\""*) ok "[$p] $k on the wrong receiver is an AttributeError";; *) bad "[$p] $k — got '$out'";; esac
  done
  out="$(curl -gs -X POST --data x "$B/act/val:kw")"
  for k in set_get claim_kw; do
    case "$out" in *"\"$k\":\"ok\""*) ok "[$p] $k by keyword works";; *) bad "[$p] $k by keyword — got '$out'";; esac
  done
  code "[$p] an uncaught malformed query is 422"          422 "$B/act/val:uncaught"
  body "[$p] ...naming invalid-input"                     '"restact_code":"invalid-input"' "$B/act/val:uncaught"
  code "[$p] a stale set_at_if is 412"                    412 -X POST --data x "$B/act/val:stale"
  code "[$p] set_at_if from a function verb is 403"       403 "$B/act/val:fncas"
  body "[$p] ...naming forbidden-side-effect"             '"restact_code":"forbidden-side-effect"' "$B/act/val:fncas"
  nbody "[$p] the refused swap wrote nothing"             '"n":"v"' "$B/act/val/f"
}

cas_matrix() {
  local p="$1" n=8 codes c bad5xx=0 got missing="" i
  say "[$p] obj.set_at_if(): create-if-absent, swap, stale, retry loop"
  dep "[$p] deploy cas:swap"   'cas:swap'   action "$CAS_SWAP"
  dep "[$p] deploy cas:omit"   'cas:omit'   action "$CAS_OMIT"
  dep "[$p] deploy cas:catch"  'cas:catch'  action "$CAS_CATCH"
  dep "[$p] deploy cas:append" 'cas:append' action "$CAS_APPEND"
  dep "[$p] deploy cas:conc"   'cas:conc'   action "$CAS_CONC"
  body "[$p] create-if-absent (expected None)" "ok" -X POST --data '{"exp":null,"val":"A"}' "$B/act/cas:swap"
  body "[$p] cas/slot is A"                    '"v":"A"' "$B/act/cas/slot"
  body "[$p] a matching-value swap"            "ok" -X POST --data '{"exp":"A","val":"B"}' "$B/act/cas:swap"
  code "[$p] a stale expected value is 412"    412  -X POST --data '{"exp":"A","val":"C"}' "$B/act/cas:swap"
  body "[$p] cas/slot is still B"              '"v":"B"' "$B/act/cas/slot"
  code "[$p] create-if-absent on a present property is 412" 412 -X POST --data '{"exp":null,"val":"Z"}' "$B/act/cas:swap"
  body "[$p] the stale swap is catchable and names its code" 'caught:precondition-failed' -X POST --data x "$B/act/cas:catch"
  body "[$p] omitted expected is create-if-absent"  "ok" -X POST --data 'first' "$B/act/cas:omit"
  code "[$p] and conflicts the second time"        412  -X POST --data 'second' "$B/act/cas:omit"
  body "[$p] cas/omit kept the first value"        '"v":"first"' "$B/act/cas/omit"
  body "[$p] append #1" "len:1" -X POST --data 'x1' "$B/act/cas:append"
  body "[$p] append #2" "len:2" -X POST --data 'x2' "$B/act/cas:append"
  body "[$p] append #3" "len:3" -X POST --data 'x3' "$B/act/cas:append"
  body "[$p] list holds all three" 'x3' "$B/act/cas/list"
  say "[$p] set_at_if under CONCURRENCY (it runs where the verb runs)"
  codes="$(concurrent_posts cas:conc "$n" c)"
  for c in $codes; do case "$c" in 5*) bad5xx=$((bad5xx+1));; esac; done
  [ "$bad5xx" = 0 ] && ok "[$p] $n concurrent appenders, no 5xx (codes: $codes)" || bad "[$p] $bad5xx of $n concurrent invocations returned 5xx (codes: $codes)"
  got="$(curl -gs "$B/act/cas/conc")"
  for i in $(seq 1 "$n"); do case "$got" in *"c$i"*) ;; *) missing="$missing c$i";; esac; done
  [ -z "$missing" ] && ok "[$p] all $n concurrent appends survived" || bad "[$p] lost appends:$missing"
  local s1 s2 sp1 sp2 sc1 sc2 spair
  s1="$RUN_DIR/py-parity-sw1.$$"; s2="$RUN_DIR/py-parity-sw2.$$"
  curl -gs -o /dev/null -w '%{http_code}' -X POST --data '{"exp":"B","val":"P"}' "$B/act/cas:swap" >"$s1" & sp1=$!
  curl -gs -o /dev/null -w '%{http_code}' -X POST --data '{"exp":"B","val":"Q"}' "$B/act/cas:swap" >"$s2" & sp2=$!
  wait "$sp1"; wait "$sp2"
  sc1="$(cat "$s1")"; sc2="$(cat "$s2")"; rm -f "$s1" "$s2"
  spair="$(printf '%s\n%s\n' "$sc1" "$sc2" | sort | tr '\n' ' ')"
  case "$spair" in
    "200 412 ") ok "[$p] exactly one of two racing swaps won ($sc1 $sc2)";;
    *) bad "[$p] racing set_at_if writers not {200,412} — got $sc1 $sc2";;
  esac
}

# The runner's refusals and bounds (monty 1.4 surface): a verb cannot read the host filesystem or
# reach a module that is not built in, and a hostile hashlib cost ends in the host's budget error.
# One positive cell: the clock and an unseeded random work.
sandbox_matrix() {
  local p="$1" out c i
  say "[$p] filesystem and import refusals, and a hostile hashlib cost"
  dep "[$p] deploy sbx:ok (positive control)" 'sbx:ok' action 'def invoke(i):
    return "ok"' '&exec=public'
  exact "[$p] the control verb answers" 'ok' -X POST --data x "$B/act/sbx:ok"
  i=0
  for src in "return open('/etc/passwd').read()" "import os
    return str(os.listdir('/'))" "import socket
    return 'x'"; do
    i=$((i+1))
    dep "[$p] deploy sbx:r$i" "sbx:r$i" action "def invoke(i):
    $src" '&exec=public'
    out="$(curl -gs -w '\n%{http_code}' -X POST --data x "$B/act/sbx:r$i")"; c="${out##*$'\n'}"
    [ "$c" = 422 ] && ok "[$p] sbx:r$i is the script-error status (HTTP 422)" || bad "[$p] sbx:r$i wanted 422, got HTTP $c: '$out'"
    case "$out" in *root:*) bad "[$p] sbx:r$i leaked the host's /etc/passwd: '$out'";; *) ok "[$p] sbx:r$i body carries no passwd content";; esac
    local msg; msg="$(printf '%s' "${out%$'\n'*}" | python3 -c 'import json,sys; print((json.load(sys.stdin).get("restact_failure") or {}).get("message",""))' 2>/dev/null)"
    case "$i" in 1|2) case "$msg" in *"unsupported operation"*) ok "[$p] sbx:r$i message carries the runner's refusal text";; *) bad "[$p] sbx:r$i wanted 'unsupported operation' in restact_failure.message, got '$out'";; esac;; esac
    case "$i" in 3) case "$msg" in *ModuleNotFoundError*) ok "[$p] an unknown import is a ModuleNotFoundError";; *) bad "[$p] import socket wanted ModuleNotFoundError, got '$out'";; esac;; esac
  done
  # The clock and an unseeded random read the host's coarse WASI clock and entropy (restactd#2199).
  dep "[$p] deploy sbx:clock" 'sbx:clock' action 'import time, random, datetime
def invoke(i):
    # wallclock-ok: compares the verb'"'"'s clock with the host'"'"'s, bounds no elapsed time
    good = abs(time.time() - int(i)) < 120 and time.time_ns() % 1000000 == 0
    good = good and datetime.datetime.now().astimezone().tzname() == "UTC"
    return ("clock-ok " if good else "clock-bad ") + str(random.random())' '&exec=public'
  local r1 r2 now
  now="$(date +%s)"  # wallclock-ok: a timestamp the verb compares, not an elapsed bound
  r1="$(curl -gs -X POST --data "$now" "$B/act/sbx:clock")"
  r2="$(curl -gs -X POST --data "$now" "$B/act/sbx:clock")"
  case "$r1" in "clock-ok "*) ok "[$p] the verb reads the host's 1 ms clock and now() is UTC";; *) bad "[$p] sbx:clock wanted 'clock-ok', got '$r1'";; esac
  [ "$r1" != "$r2" ] && ok "[$p] an unseeded random is fresh per call" || bad "[$p] two calls drew the same random: '$r1'"
  # A deploy with the default wall (no lifted WALL) so the budget ends the run quickly.
  code "[$p] deploy sbx:burn" 201 ${AUTH[@]+"${AUTH[@]}"} -X POST -H "$PY" --data-binary 'import hashlib
def invoke(i):
    return hashlib.pbkdf2_hmac("sha256", b"p", b"s", 2**31-1).hex()' "$B/act/modules?verb=sbx:burn&kind=action&lang=text/x-python&exec=public"
  c="$(curl -gs -o /dev/null -m 60 -w '%{http_code}' -X POST --data x "$B/act/sbx:burn")"
  case "$c" in 429|504) ok "[$p] pbkdf2 with 2**31-1 rounds (the largest count 1.4.0 accepts; more is a catchable OverflowError) ends in the host budget error (HTTP $c)";; *) bad "[$p] pbkdf2 burn wanted 429 or 504, got HTTP $c";; esac
  code "[$p] the host is still healthy" 200 "$B/healthz"
}

# An absent object (none of its own data) yields no inherited value and no declared default on the bound
# get, get_at and the data plane; the verb's own set makes it exist for the rest of the invocation (restact#539).
absent_matrix() {
  local p="$1" props='{"dataProperties":[{"name":"pub","inherit":true},{"name":"dflt","inherit":true,"default":"DEF"}]}' g
  say "[$p] absent object: no inherited value, no declared default (bound get, get_at, data plane)"
  dep "[$p] deploy ab:decl" 'ab:decl' action 'def invoke(i):
    return "d"'
  code "[$p] declare ab props" 204 -X PUT -H 'Content-Type: application/json' --data "$props" "$B/act/ab:decl/props"
  code "[$p] seed the holder ab" 201 -X PUT -H 'Content-Type: application/json' --data '{"pub":"OPEN"}' "$B/act/ab"
  dep "[$p] deploy ab/{id}:r" 'ab/%7Bid%7D:r' action 'def invoke(i):
    return {"g": obj.get("pub"), "d": obj.get("dflt"), "ga": obj.get_at("ab/9", "pub"), "gd": obj.get_at("ab/9", "dflt")}'
  code "[$p] declare ab/{id}:r props" 204 -X PUT -H 'Content-Type: application/json' --data "$props" "$B/act/ab/%7Bid%7D:r/props"
  code "[$p] control: the holder's own data plane read" 200 "$B/act/ab"
  g="$(curl -gs -X POST "$B/act/ab/9:r")"
  case "$g" in *'"g"'*) ok "[$p] vacuity: the verb ran and answered ($g)";; *) bad "[$p] the verb did not answer as expected: '$g'";; esac
  for k in g d ga gd; do
    case "$g" in *"\"$k\":null"*) ok "[$p] $k reads None on the absent ab/9";; *) bad "[$p] $k did not read None on absent ab/9: '$g'";; esac
  done
  code "[$p] the data plane reads absent ab/9 as 404" 404 "$B/act/ab/9"
  dep "[$p] deploy ab/{id}:w" 'ab/%7Bid%7D:w' action 'def invoke(i):
    obj.set("wnote", "x")
    return {"g": obj.get("pub"), "d": obj.get("dflt")}'
  code "[$p] declare ab/{id}:w props" 204 -X PUT -H 'Content-Type: application/json' --data '{"dataProperties":[{"name":"wnote"}]}' "$B/act/ab/%7Bid%7D:w/props"
  exact "[$p] after its own set, bound get inherits and reads the default" '{"g":"OPEN","d":"DEF"}' -X POST "$B/act/ab/10:w"
  body "[$p] the committed ab/10 shows the inherited value" '"pub":"OPEN"' "$B/act/ab/10"
}

identity_matrix() {
  local p="$1"
  say "[$p] caller.actor() / caller.invoker() on an unauthenticated host"
  dep "[$p] deploy idn:actor" 'idn:actor' action 'def invoke(i):
    return {"actor": caller.actor()}'
  exact "[$p] with no delegation actor() reads None" '{"actor":null}' -X POST --data x "$B/act/idn:actor"
  dep "[$p] deploy idn:both" 'idn:both' action 'def invoke(i):
    return {"invoker": caller.invoker()}'
  code "[$p] invoker() without the grant is refused" 403 -X POST --data x "$B/act/idn:both"
  body "[$p] ...with the fixed sentence" 'this verb may not ask who started the call; deploy it with invoker=1' -X POST --data x "$B/act/idn:both"
  say "[$p] caller.subject_kind() and obj.set_subject* link (ADR-0173 D6/D7)"
  dep "[$p] deploy idn:kind" 'idn:kind' action 'def invoke(i):
    r = {"kind": caller.subject_kind()}
    for n, f in (("set", lambda: obj.set_subject("who")), ("setat", lambda: obj.set_subject_at("other/1", "who"))):
        try:
            f()
            r[n] = "ok"
        except Exception as e:
            r[n] = "nosubject" if "no subject to write" in str(e) else "ERR:" + str(e)
    return r'
  body "[$p] subject_kind reads pairwise on a host that does not disclose (ADR-0173 D1)" '"kind":"pairwise"' -X POST --data x "$B/act/idn:kind"
  body "[$p] set_subject by the anonymous caller passes the write checks, then refuses: no subject (ADR-0173 D7)" '"set":"nosubject"' -X POST --data x "$B/act/idn:kind"
  body "[$p] set_subject_at by the anonymous caller refuses the same way" '"setat":"nosubject"' -X POST --data x "$B/act/idn:kind"
}

[ -f "$PY_RUNNER" ] || { [ "${RESTACT_REQUIRE_PY:-0}" = 1 ] && { echo "RESTACT_REQUIRE_PY=1 but the Python runner is unavailable ($PY_RUNNER)"; exit 2; }; echo "skip: Python runner not built (scripts/build-py-runner.sh)"; exit 0; }

# set-at-if for a principal who may write a property and may not read it: `expected` is never compared, so
# the stored value, a wrong value and none are all precondition-failed and the value stays. Controls: the
# owner (who reads) swaps on a match and fails on a mismatch; at a path with no object none creates it.
# Needs HS256 (a drop box is `read: [owner]`); runs on both executor backends.
CAS_NR='import json
def invoke(i):
    p = json.loads(i)
    try:
        if "exp" in p:
            obj.set_at_if(p["path"], p["k"], p["v"], p["exp"])
        else:
            obj.set_at_if(p["path"], p["k"], p["v"])
        return "ok"
    except Exception as e:
        return "precondition-failed" if "precondition-failed" in str(e) else "other:" + str(e)'
nr_leg() {
  local p="$1"; shift
  if ! command -v openssl >/dev/null 2>&1; then echo "skip: the writer-who-may-not-read leg needs openssl to mint JWTs"; return; fi
  SECRET="py-nr-secret-$$-padding-to-32-bytes"
  b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
  mint() { local sub="$1" exp h pl sig; exp=$(( $(date +%s) + 3600 ));
    h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
    pl=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
    sig=$(printf '%s' "$h.$pl" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
    printf '%s.%s.%s' "$h" "$pl" "$sig"; }
  start_host RESTACT_JWT_SECRET="$SECRET" "$@" || return
  local A=(-H "Authorization: Bearer $(mint alice)") BOB=(-H "Authorization: Bearer $(mint bob)") J=(-H 'Content-Type: application/json')
  AUTH=("${A[@]}")
  say "[$p] set_at_if for a writer who may not read (Python tier)"
  dep "[$p] alice deploys nr:cas" 'nr:cas' action "$CAS_NR" '&exec=public'
  code "[$p] alice creates the drop box nr/1" 201 "${A[@]}" -X PUT "${J[@]}" --data '{"k":"x","$policy":{"read":["owner"],"write":["public"],"delete":["owner"]}}' "$B/act/nr/1"
  code "[$p] control: bob cannot read it" 404 "${BOB[@]}" "$B/act/nr/1"
  exact "[$p] control: bob can run the verb (a free path create)" 'ok' "${BOB[@]}" -X POST --data '{"path":"nrfree","k":"k","v":"first"}' "$B/act/nr:cas"
  body "[$p] a second create-if-absent at that path fails" 'precondition-failed' "${BOB[@]}" -X POST --data '{"path":"nrfree","k":"k","v":"second"}' "$B/act/nr:cas"
  body "[$p] drop box: the stored value as expected" 'precondition-failed' "${BOB[@]}" -X POST --data '{"path":"nr/1","k":"k","v":"bob","exp":"x"}' "$B/act/nr:cas"
  body "[$p] drop box: a wrong value" 'precondition-failed' "${BOB[@]}" -X POST --data '{"path":"nr/1","k":"k","v":"bob","exp":"zzz"}' "$B/act/nr:cas"
  body "[$p] drop box: none (omitted)" 'precondition-failed' "${BOB[@]}" -X POST --data '{"path":"nr/1","k":"k","v":"bob"}' "$B/act/nr:cas"
  body  "[$p] the stored value never changed" '"k":"x"' "${A[@]}" "$B/act/nr/1"
  # Controls on their own object, so a host that wrongly lets bob's `none` overwrite nr/1 cannot break them.
  code "[$p] alice creates nr/2" 201 "${A[@]}" -X PUT "${J[@]}" --data '{"k":"x","$policy":{"read":["owner"],"write":["public"],"delete":["owner"]}}' "$B/act/nr/2"
  body "[$p] control: the owner's stale expected fails" 'precondition-failed' "${A[@]}" -X POST --data '{"path":"nr/2","k":"k","v":"alice","exp":"zzz"}' "$B/act/nr:cas"
  exact "[$p] control: the owner's matching swap lands" 'ok' "${A[@]}" -X POST --data '{"path":"nr/2","k":"k","v":"alice","exp":"x"}' "$B/act/nr:cas"
  body "[$p] control: and it was stored" '"k":"alice"' "${A[@]}" "$B/act/nr/2"

  dep "[$p] alice deploys nrm:decl (member acl write, no read)" 'nrm:decl' action 'def invoke(i):
    return "d"' '&exec=public'
  code "[$p] alice declares m" 204 "${A[@]}" -X PUT "${J[@]}" --data '{"dataProperties":[{"name":"m","acl":{"read":["owner"],"write":["public"]}}]}' "$B/act/nrm:decl/props"
  code "[$p] alice creates nrm" 201 "${A[@]}" -X PUT "${J[@]}" --data '{"m":"x","open":"o","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}' "$B/act/nrm"
  code "[$p] control: bob reads the object" 200 "${BOB[@]}" "$B/act/nrm"
  body "[$p] member: the stored value as expected" 'precondition-failed' "${BOB[@]}" -X POST --data '{"path":"nrm","k":"m","v":"bob","exp":"x"}' "$B/act/nr:cas"
  body "[$p] member: none" 'precondition-failed' "${BOB[@]}" -X POST --data '{"path":"nrm","k":"m","v":"bob"}' "$B/act/nr:cas"
  body  "[$p] the member never changed" '"m":"x"' "${A[@]}" "$B/act/nrm"
  exact "[$p] control: a member bob may read swaps on a match" 'ok' "${BOB[@]}" -X POST --data '{"path":"nrm","k":"open","v":"o2","exp":"o"}' "$B/act/nr:cas"
  AUTH=()
}

# ---- request / response globals (ADR-0161 D16) --------------------------------------------------
# A verb that is not an HTTP verb holds neither global: a call of any function of either, `method()` and
# `header()` included, ends the invocation as 500 `trap`, and catching the error changes nothing.
http_globals_matrix() {
  local p="$1"
  local c v
  for c in "m:request.method()" "h:request.header('x-a')" "ss:response.set_status(201)" "sh:response.set_header('content-language', 'en')" "sc:response.set_content_type('text/csv')"; do
    v="${c%%:*}"; c="${c#*:}"
    dep "[$p] deploys hg:$v calling $c without http=true" "hg:$v" action "def invoke(i):
    $c
    return 'RAN_OK'" '&exec=public'
    code "[$p] $c in a plain verb is 500" 500 -X POST --data x "$B/act/hg:$v"
    body "[$p] $c names the code trap" 'trap' -X POST --data x "$B/act/hg:$v"
    nbody "[$p] $c never lets the verb finish" 'RAN_OK' -X POST --data x "$B/act/hg:$v"
    dep "[$p] deploys hg:${v}c catching the call" "hg:${v}c" action "def invoke(i):
    try:
        $c
    except Exception:
        return 'RAN_OK'
    return 'RAN_OK'" '&exec=public'
    code "[$p] a caught $c is still 500" 500 -X POST --data x "$B/act/hg:${v}c"
    body "[$p] a caught $c names the code trap" 'trap' -X POST --data x "$B/act/hg:${v}c"
    nbody "[$p] a caught $c never lets the verb finish" 'RAN_OK' -X POST --data x "$B/act/hg:${v}c"
  done

  dep "[$p] deploys hg:ok touching neither global" 'hg:ok' action 'def invoke(i):
    return "RAN_OK"' '&exec=public'
  exact "[$p] control: a plain verb that touches neither global answers" 'RAN_OK' -X POST --data x "$B/act/hg:ok"

  dep "[$p] deploys hg:shadow assigning both globals" 'hg:shadow' action 'response = "mine"
request = "also"
def invoke(i):
    return response + "/" + request' '&exec=public'
  exact "[$p] a module-level assignment shadows the globals" 'mine/also' -X POST --data x "$B/act/hg:shadow"

  dep "[$p] deploys hg:recv calling a setter on the wrong receiver" 'hg:recv' action 'def invoke(i):
    return obj.set_status(201)' '&exec=public'
  code "[$p] obj.set_status is an error, not a setter" 422 -X POST --data x "$B/act/hg:recv"
  dep "[$p] deploys hg:recv2 calling request.set_status" 'hg:recv2' action 'def invoke(i):
    return request.set_status(201)' '&exec=public'
  code "[$p] request.set_status is an error, not a setter" 422 -X POST --data x "$B/act/hg:recv2"
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }

say "Discovery advertises the feature tokens the Python tier now backs"
start_host || exit 1
for t in object-self-path verb-object-query object-cas identity-invoker text/x-python; do
  body "discovery advertises $t" "$t" "$B/.well-known/restact"
done
# The 8-appender cas cell is the most timing-sensitive, so it runs first, while few verbs are deployed.
cas_matrix "inproc"
validation_matrix "inproc"
path_matrix "inproc"
query_matrix "inproc"
select_matrix "inproc"
typed_matrix "inproc"
remove_if_matrix "inproc"
ephemeral_matrix "inproc"
absent_matrix "inproc"
cap_leg
identity_matrix "inproc"
sandbox_matrix "inproc"
http_globals_matrix "inproc"

say "runs_as=owner, invoker and ACL parity under HS256 auth"
if ! command -v openssl >/dev/null 2>&1; then
  echo "skip: the auth leg needs openssl to mint JWTs"
else
  SECRET="py-parity-test-secret-$$-padding-to-32-bytes"
  b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
  mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ));
    h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
    p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
    sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
    printf '%s.%s.%s' "$h" "$p" "$sig"; }
  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1
  A=(-H "Authorization: Bearer $(mint alice)")
  BOB=(-H "Authorization: Bearer $(mint bob)")
  AUTH=("${A[@]}")

  # path: the principal switches under runs_as=owner, the bound object does not.
  dep "alice deploys rao/{id}:where runs_as=owner" 'rao/%7Bid%7D:where' function 'def invoke(i):
    return {"p": obj.path(), "as": caller.subject()}' '&runs_as=owner&exec=public'
  dep "alice deploys rao/{id}:plain (no switch)" 'rao/%7Bid%7D:plain' function 'def invoke(i):
    return {"p": obj.path(), "as": caller.subject()}' '&exec=public'
  r1=$(curl -gs "${BOB[@]}" "$B/act/rao/x1:where"); r2=$(curl -gs "${A[@]}" "$B/act/rao/x2:where"); rp=$(curl -gs "${BOB[@]}" "$B/act/rao/x1:plain")
  same "bob's invoke reads rao/x1" 'rao/x1' "$(jf p <<<"$r1")"
  same "alice's own invoke reads rao/x2" 'rao/x2' "$(jf p <<<"$r2")"
  is_pw "bob's switched frame reads a pairwise identifier" "$(jf as <<<"$r1")"
  same "bob's switched frame reads what alice reads" "$(jf as <<<"$r2")" "$(jf as <<<"$r1")"
  is_pw "bob's unswitched call reads a pairwise identifier" "$(jf as <<<"$rp")"
  differ "control: bob unswitched reads other than the owner's frame" "$(jf as <<<"$rp")" "$(jf as <<<"$r1")"

  # invoker: the real caller under a switched frame, only with the grant.
  INV='def invoke(i):
    return {"subj": caller.subject(), "inv": caller.invoker()}'
  dep "alice deploys inv:who (runs_as=owner, invoker=1)" 'inv:who' action "$INV" '&exec=public&runs_as=owner&invoker=1'
  dep "alice deploys inv:whoUngranted (runs_as=owner)"   'inv:whoUngranted' action "$INV" '&exec=public&runs_as=owner'
  dep "alice deploys inv:subjUngranted (runs_as=owner)" 'inv:subjUngranted' action 'def invoke(i):
    return {"subj": caller.subject()}' '&exec=public&runs_as=owner'
  dep "alice deploys act:who" 'act:who' action 'def invoke(i):
    return {"s": caller.subject(), "a": caller.actor()}' '&exec=public'
  g=$(curl -gs "${BOB[@]}" -X POST --data x "$B/act/inv:who"); ga=$(curl -gs "${A[@]}" -X POST --data x "$B/act/inv:who")
  u=$(curl -gs "${BOB[@]}" -X POST --data x "$B/act/inv:subjUngranted"); pb=$(curl -gs "${BOB[@]}" -X POST --data x "$B/act/act:who")
  is_pw "bob triggers alice's granted verb: subject is pairwise" "$(jf subj <<<"$g")"
  is_pw "...and the invoker is pairwise" "$(jf inv <<<"$g")"
  same "...the subject is what alice reads of her own verb" "$(jf subj <<<"$ga")" "$(jf subj <<<"$g")"
  differ "...the invoker is not the switched subject" "$(jf inv <<<"$g")" "$(jf subj <<<"$g")"
  same "...the invoker is what bob reads of an alice-owned verb" "$(jf s <<<"$pb")" "$(jf inv <<<"$g")"
  same "without the grant the switched subject is the same" "$(jf subj <<<"$g")" "$(jf subj <<<"$u")"
  code "the SAME script without the grant is refused" 403 "${BOB[@]}" -X POST --data x "$B/act/inv:whoUngranted"
  body "...with the fixed sentence" 'this verb may not ask who started the call; deploy it with invoker=1' "${BOB[@]}" -X POST --data x "$B/act/inv:whoUngranted"
  # actor: no delegation anywhere, so None, whoever calls.
  aw=$(curl -gs "${A[@]}" -X POST --data x "$B/act/act:who"); bw=$(curl -gs "${BOB[@]}" -X POST --data x "$B/act/act:who")
  is_pw "alice's own call reads a pairwise subject" "$(jf s <<<"$aw")"
  same "alice's own call: actor None" '' "$(jf a <<<"$aw")"
  is_pw "bob's own bearer reads a pairwise subject" "$(jf s <<<"$bw")"
  same "bob's own bearer: actor None" '' "$(jf a <<<"$bw")"
  differ "alice and bob read different identifiers of one owner's verb" "$(jf s <<<"$aw")" "$(jf s <<<"$bw")"

  # query ACL parity: a non-owner neither sees the row nor gets an oracle through a predicate.
  dep "alice deploys q:one" 'q:one' function "$Q_ONE" '&exec=public'
  code "alice seeds vault/1" 201 "${A[@]}" -X PUT -H 'Content-Type: application/json' --data '{"body":"s1","$policy":{"read":["owner"]}}' "$B/act/vault/1"
  code "alice seeds vault/3" 201 "${A[@]}" -X PUT -H 'Content-Type: application/json' --data '{"body":"open","$policy":{"read":["public"]}}' "$B/act/vault/3"
  qbody  "owner's query sees s1"            '"body":"s1"'   q:one '{"prefix":"vault/","limit":50}' "${A[@]}"
  qnbody "non-owner's query hides s1"       '"body":"s1"'   q:one '{"prefix":"vault/","limit":50}' "${BOB[@]}"
  qnbody "and the private path"             'vault/1'       q:one '{"prefix":"vault/","limit":50}' "${BOB[@]}"
  qbody  "non-owner still sees the public row" '"body":"open"' q:one '{"prefix":"vault/","limit":50}' "${BOB[@]}"
  qbody  "denied predicate matches nothing" '"objects":[]'  q:one '{"prefix":"vault/","predicate":{"key":"body","value":"s1"},"limit":50}' "${BOB[@]}"
  qbody  "owner's identical predicate hits" '"path":"vault/1"' q:one '{"prefix":"vault/","predicate":{"key":"body","value":"s1"},"limit":50}' "${A[@]}"
  AUTH=()
fi

say "Under process isolation (the capability runs in the worker over the same store)"
start_host RESTACT_ISOLATION=process || exit 1
for t in object-self-path verb-object-query object-cas identity-invoker; do
  body "discovery advertises $t (isolation)" "$t" "$B/.well-known/restact"
done
cas_matrix "isolation"
validation_matrix "isolation"
path_matrix "isolation"
query_matrix "isolation"
select_matrix "isolation"
typed_matrix "isolation"
remove_if_matrix "isolation"
ephemeral_matrix "isolation"
absent_matrix "isolation"
identity_matrix "isolation"
sandbox_matrix "isolation"
http_globals_matrix "isolation"

nr_leg "inproc"
nr_leg "isolation" RESTACT_ISOLATION=process

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
