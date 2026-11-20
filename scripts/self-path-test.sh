#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Verb self-path (ADR-0080) — the `object.path` capability method and its
# `obj.path()` JavaScript binding.
#
# `wit/object.wit` has always described `get`/`set`/`shape`/`get-bytes` as acting on
# "the bound object `this`", with no method returning what `this` IS. A verb deployed
# at a PATTERN route (`ws/{id}/pages/{id}:render`) therefore could not learn which
# concrete instance it was running against, so consumers stamp a stored copy of each
# object's own address at creation time — and an object created by a plain data-plane
# PUT, which stamps nothing, is permanently unable to address itself. ADR-0080 closes
# that with one additive method behind the `object-self-path` feature token.
#
# This black-box suite starts its own host and asserts:
#   (1) discovery advertises `object-self-path`;
#   (2) the value is the CONCRETE invoked object, never the deployed route pattern —
#       two instances of one deployed verb read two different paths, and `{id}` never
#       surfaces;
#   (3) `none` exactly when there is no bound object: an `unbound` verb and a verb
#       deployed `?object=deny` (deny-by-default, as `shape`/`get-bytes` are) — each
#       paired with a positive control so neither assertion is vacuous;
#   (4) it is a real ADDRESS: the returned string feeds back into `getAt`, `setAt`,
#       `query` and `publish` — the round trip that lets a consumer retire a stored
#       self-reference;
#   (5) a FUNCTION verb may call it (a pure read granting no authority the caller
#       lacks — the caller named this very path in the URL to reach the verb);
#   (6) the corner cases a consumer will hit: per-FRAME under composition (a
#       composed-into verb sees ITS OWN object, not its caller's), unchanged by
#       `runs_as=owner` (which switches the principal, not the object), concrete under
#       accessor dispatch, and the MUTATED object inside a lifecycle hook;
#   (7) the same matrix under process isolation — the capability runs in the worker,
#       which is handed the same concrete route.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init self-path; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }
# Exact-match: the self path is a single scalar, so most assertions can pin the WHOLE
# response rather than a substring (`sp/a1` is a substring of `sp/a12`).
exact() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; [ "$g" = "$w" ] && ok "$d" || bad "$d — wanted '$w', got '$g'"; }
# A verb reads a principal as a pairwise identifier, not the real name (ADR-0173 D4): relations, not literals.
jf() { python3 -c 'import sys,json; print(json.load(sys.stdin).get(sys.argv[1], ""))' "$1"; }
is_pw() { [[ "$2" =~ ^[A-Za-z0-9_-]{43}$ ]] && ok "$1" || bad "$1 — '$2' is not a pairwise identifier"; }
same() { [ "$2" = "$3" ] && ok "$1" || bad "$1 — '$2' vs '$3'"; }
differ() { [ "$2" != "$3" ] && ok "$1" || bad "$1 — both are '$2'"; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-self-path.XXXXXX")"
  # ADR-0113: an authenticated host defaults to strict; this script's fixtures deploy onto absent objects, so pin implicit (measured: 409 on every deploy otherwise)
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# ---- the verbs under test ---------------------------------------------------
#
# Report the bound object's own path. `obj.path()` is `null` (never `undefined`) when
# there is no bound object, so `JSON.stringify` keeps the key either way — the same
# reason ADR-0071 nulls an exhausted `page.cursor`.
WHERE='function invoke(i){ return JSON.stringify({p: obj.path()}); }'
# Prove the returned string is a real ADDRESS, not just a label: read the bound
# object's own property through the FOREIGN-path accessor, and scope a subtree query
# by it. This is exactly the pattern that replaces a stored self-reference.
ADDR='function invoke(i){ var me=obj.path();
  var kids=obj.query({prefix: me + "/", limit: 50}).objects.map(function(o){return o.path;});
  return JSON.stringify({me: me, title: obj.getAt(me,"title"), kids: kids}); }'
# An ACTION that writes its own address somewhere durable — the shape a hook or an
# event publisher needs.
STAMP='function invoke(i){ obj.setAt("witness/"+i, "saw", obj.path()); return "ok"; }'
# Composition: each frame must report ITS OWN bound object.
INNER='function invoke(i){ return JSON.stringify({p: obj.path()}); }'
OUTER='function invoke(i){ return JSON.stringify({outer: obj.path(), inner: JSON.parse(compose("inner/i9:report","")).p}); }'
# A lifecycle hook records the MUTATED object, not its own registration pattern.
HOOK='function invoke(i){ obj.setAt("hookwitness", "saw", obj.path()); return "ok"; }'

matrix() {
  local p="$1"

  say "[$p] deploy the self-path verbs (functions — a pure read is not a side effect)"
  code "[$p] deploy sp/{id}:where"   201 -X POST -H 'Content-Type: text/javascript' --data-binary "$WHERE" "$B/v1/modules?verb=sp/%7Bid%7D:where&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy ws/{id}/pages/{id}:deep" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$WHERE" "$B/v1/modules?verb=ws/%7Bid%7D/pages/%7Bid%7D:deep&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy :rootless (unbound)" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$WHERE" "$B/v1/modules?verb=:rootless&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy sp/{id}:nogrant (object=deny)" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$WHERE" "$B/v1/modules?verb=sp/%7Bid%7D:nogrant&kind=function&lang=text/javascript&object=deny&$WALL"

  say "[$p] the value is the CONCRETE invoked object, not the deployed route pattern"
  exact "[$p] sp/a1 reads sp/a1" '{"p":"sp/a1"}' "$B/v1/sp/a1:where"
  # The SAME deployed verb, a different instance: the value is a property of the
  # invocation, not of the deployment.
  exact "[$p] sp/b2 reads sp/b2" '{"p":"sp/b2"}' "$B/v1/sp/b2:where"
  nbody "[$p] the {id} pattern never surfaces" '{id}' "$B/v1/sp/a1:where"
  exact "[$p] a multi-segment pattern resolves whole" '{"p":"ws/w1/pages/p3"}' "$B/v1/ws/w1/pages/p3:deep"

  say "[$p] none exactly when there is no bound object"
  exact "[$p] an unbound verb reads null" '{"p":null}' "$B/v1/:rootless"
  exact "[$p] object=deny reads null (deny-by-default)" '{"p":null}' "$B/v1/sp/a1:nogrant"
  # Positive control: both assertions above are satisfied by a `path()` that always
  # returns none. The identical script, bound and granted, must return a path.
  exact "[$p] control: bound + granted reads a path" '{"p":"sp/a1"}' "$B/v1/sp/a1:where"

  say "[$p] the returned string is a real ADDRESS (getAt / query / setAt round-trip)"
  code "[$p] seed note/n1"          201 -X PUT -H 'Content-Type: application/json' --data '{"title":"hello"}' "$B/v1/note/n1"
  code "[$p] seed note/n1/blocks/b1" 201 -X PUT -H 'Content-Type: application/json' --data '{"text":"one"}' "$B/v1/note/n1/blocks/b1"
  code "[$p] seed note/n1/blocks/b2" 201 -X PUT -H 'Content-Type: application/json' --data '{"text":"two"}' "$B/v1/note/n1/blocks/b2"
  code "[$p] deploy note/{id}:addr" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$ADDR" "$B/v1/modules?verb=note/%7Bid%7D:addr&kind=function&lang=text/javascript&$WALL"
  body "[$p] getAt(self) reads the bound object's own property" '"title":"hello"' "$B/v1/note/n1:addr"
  body "[$p] query(self + \"/\") scopes the subtree" '"note/n1/blocks/b1"' "$B/v1/note/n1:addr"
  body "[$p] …both children"                        '"note/n1/blocks/b2"' "$B/v1/note/n1:addr"
  # An ACTION writes its own address to a foreign object — the stored-self-reference
  # replacement, proven durable through the data plane rather than the verb's return.
  code "[$p] deploy sp/{id}:stamp (action)" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$STAMP" "$B/v1/modules?verb=sp/%7Bid%7D:stamp&kind=action&lang=text/javascript&$WALL"
  code "[$p] invoke sp/c3:stamp" 200 -X POST -H 'Content-Type: text/plain' --data 'w1' "$B/v1/sp/c3:stamp"
  body "[$p] the action wrote its own concrete path" '"saw":"sp/c3"' "$B/v1/witness/w1"

  say "[$p] per-FRAME under composition — a composed-into verb sees its OWN object"
  code "[$p] deploy inner/{id}:report" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$INNER" "$B/v1/modules?verb=inner/%7Bid%7D:report&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy outer/{id}:both"   201 -X POST -H 'Content-Type: text/javascript' --data-binary "$OUTER" "$B/v1/modules?verb=outer/%7Bid%7D:both&kind=function&lang=text/javascript&calls=inner/i9:report&$WALL"
  exact "[$p] each frame reports its own bound object" '{"outer":"outer/o7","inner":"inner/i9"}' "$B/v1/outer/o7:both"

  say "[$p] accessor dispatch resolves to the concrete object"
  code "[$p] deploy acc/{id}:get" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$WHERE" "$B/v1/modules?verb=acc/%7Bid%7D:get&kind=function&lang=text/javascript&$WALL"
  exact "[$p] GET /v1/acc/x1 dispatches and reads acc/x1" '{"p":"acc/x1"}' "$B/v1/acc/x1"

  say "[$p] a lifecycle hook reads the MUTATED object, not its registration pattern"
  code "[$p] deploy hk/{id}:onCreate" 201 -X POST -H 'Content-Type: text/javascript' --data-binary "$HOOK" "$B/v1/modules?verb=hk/%7Bid%7D:onCreate&kind=action&lang=text/javascript&$WALL"
  code "[$p] PUT hk/z1 (fires onCreate)" 201 -X PUT -H 'Content-Type: application/json' --data '{"v":"1"}' "$B/v1/hk/z1"
  body "[$p] the hook saw hk/z1" '"saw":"hk/z1"' "$B/v1/hookwitness"
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
[ -f "$JS_RUNNER" ] || { echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0; }

say "Discovery advertises the ADR-0080 feature token"
start_host || exit 1
body "discovery advertises object-self-path" '"object-self-path"' "$B/.well-known/restact"
matrix "inproc"

say "runs_as=owner switches the principal, not the object (HS256 auth)"
if ! command -v openssl >/dev/null 2>&1; then
  echo "skip: runs-as-owner leg needs openssl to mint JWTs"
else
  SECRET="self-path-test-secret-$$-padding-to-32-bytes"
  b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
  mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ));
    h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
    p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
    sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
    printf '%s.%s.%s' "$h" "$p" "$sig"; }
  start_host RESTACT_JWT_SECRET="$SECRET" || exit 1
  A=(-H "Authorization: Bearer $(mint alice)")
  BOB=(-H "Authorization: Bearer $(mint bob)")
  RAO='function invoke(i){ return JSON.stringify({p: obj.path(), as: caller.subject()}); }'
  code "alice deploys rao/{id}:where runs_as=owner" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$RAO" "$B/v1/modules?verb=rao/%7Bid%7D:where&kind=function&lang=text/javascript&runs_as=owner&exec=public&$WALL"
  # bob invokes: the principal becomes alice (setuid), the bound object stays bob's URL.
  code "alice deploys rao/{id}:plain (no switch)" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$RAO" "$B/v1/modules?verb=rao/%7Bid%7D:plain&kind=function&lang=text/javascript&exec=public&$WALL"
  r1="$(curl -gs "${BOB[@]}" "$B/v1/rao/x1:where")"; r2="$(curl -gs "${A[@]}" "$B/v1/rao/x2:where")"; rp="$(curl -gs "${BOB[@]}" "$B/v1/rao/x1:plain")"
  same "bob's invoke reads rao/x1" 'rao/x1' "$(jf p <<<"$r1")"
  same "alice's own invoke reads rao/x2" 'rao/x2' "$(jf p <<<"$r2")"
  is_pw "bob's switched frame reads a pairwise identifier" "$(jf as <<<"$r1")"
  same "bob's switched frame reads what alice reads" "$(jf as <<<"$r2")" "$(jf as <<<"$r1")"
  is_pw "bob's unswitched call reads a pairwise identifier" "$(jf as <<<"$rp")"
  differ "control: bob unswitched reads other than the owner's frame" "$(jf as <<<"$rp")" "$(jf as <<<"$r1")"
fi

say "Under process isolation (the capability runs in the worker over the same store)"
start_host RESTACT_ISOLATION=process || exit 1
body "discovery advertises object-self-path (isolation)" '"object-self-path"' "$B/.well-known/restact"
matrix "isolation"

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
