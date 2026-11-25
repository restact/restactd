#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Atomic-invocation consistency (ADR-0013 level / ADR-0046, opt-in via
# RESTACT_CONSISTENCY=atomic-invocation): ALL the data one verb invocation
# mutates — its bound object's buffered writes AND its foreign `set-at` targets
# (buffered in this mode instead of committing mid-invocation) — commits on
# normal return and is DISCARDED in full on a trap.
#
# Starts its own host and asserts:
#   (1) the default host advertises `conditional` (no behavior change);
#   (2) under RESTACT_CONSISTENCY=atomic-invocation discovery advertises it;
#   (3) a trapping invocation discards its WHOLE write set (bound + foreign) —
#       neither object is created/half-written;
#   (4) a successful invocation commits the whole set, with in-flight
#       read-your-writes on the buffered foreign path;
#   (5) the same matrix under process isolation (the env reaches the worker);
#   (6) ADR-0046's amendment (2026-08-08): `set-at-if` is REFUSED inside an
#       atomic-invocation frame — no compare, no write, guest-visible code
#       `unsupported-consistency` — and discovery WITHDRAWS the `object-cas`
#       token at that level, off the same `consistency_from_env()` seam as the
#       `"consistency"` field itself, on both backends;
#   (7) the default (`conditional`) host still advertises `object-cas` and
#       `obj.setAtIf` still behaves exactly as before (unaffected).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init atomic; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-atomic.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# The "trade": a bound write + a foreign set-at, then an optional abort.
TRADE='function invoke(i){ obj.set("gold","10"); obj.setAt("vault/1","holder","alice"); if(String(i)==="boom") throw new Error("abort"); return obj.getAt("vault/1","holder")||"none"; }'

# A reserved-name foreign write caught inline: the bound write still commits and the
# refused `@x` lands nowhere (the atomic buffered foreign path refuses before buffering).
RESV='function invoke(i){ obj.set("a","1"); try { obj.setAt("o/2","@x","v"); return "no-error"; } catch(e){ return String((e&&e.message)||""); } }'

# A single-shot CAS verb that CATCHES the host error inline (rather than
# letting it trap the invocation), so the returned body proves `set-at-if`
# ITSELF performed no compare and no write — independent of the atomic
# frame's own separate all-or-nothing discard-on-trap mechanism. The host
# error's structured code rides SOH-delimited inside `e.message` (no `.code`
# property on either scripting tier — ADR-0061 §"Distinguishing host errors").
CAS_REFUSED='function invoke(i){ try { obj.setAtIf("cas/refused","v","X",undefined); return "no-error"; } catch(e){ return String((e&&e.message)||""); } }'

# The ordinary (default-level) CAS verb, unchanged from cas-test.sh's own
# fixture — used here only to prove the default level's `obj.setAtIf` is
# byte-identical after this amendment, not to duplicate cas-test.sh's fuller
# concurrency coverage.
CAS_SWAP='function invoke(i){ var p=JSON.parse(i); obj.setAtIf("cas/slot","v",String(p.val), p.exp===null?undefined:String(p.exp)); return "ok"; }'

# matrix <label> — the discard-on-trap / commit-on-success assertions.
matrix() {
  local p="$1"
  code "[$p] deploy bank:trade" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$TRADE" "$B/v1/modules?verb=bank:trade&kind=action&lang=text/javascript&$WALL"
  # Trap → the whole write set is discarded: neither object exists.
  local c; c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST --data-binary 'boom' "$B/v1/bank:trade")"
  [ "$c" != "200" ] && ok "[$p] trapping invocation surfaces an error (HTTP $c)" || bad "[$p] trap must not return 200"
  code "[$p] bound write discarded with the trap (404)"   404 "$B/v1/bank"
  code "[$p] foreign write discarded with the trap (404)" 404 "$B/v1/vault/1"
  # Success → the whole set commits; the return value proves read-your-writes
  # on the buffered foreign path.
  body "[$p] success returns the buffered foreign read" "alice" -X POST --data-binary 'ok' "$B/v1/bank:trade"
  body "[$p] bound write committed"   '"gold":"10"'      "$B/v1/bank"
  body "[$p] foreign write committed" '"holder":"alice"' "$B/v1/vault/1"

  # ── ADR-0046's amendment: set-at-if is refused inside an atomic frame ──────
  say "[$p] set-at-if refused inside the atomic frame (no compare, no write)"
  code "[$p] deploy cas:refused" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$CAS_REFUSED" "$B/v1/modules?verb=cas:refused&kind=action&lang=text/javascript&$WALL"
  code "[$p] the invocation itself does not trap (200)" 200 -X POST --data-binary 'go' "$B/v1/cas:refused"
  body "[$p] the guest sees unsupported-consistency" "unsupported-consistency" -X POST --data-binary 'go' "$B/v1/cas:refused"
  code "[$p] set-at-if wrote nothing (404)" 404 "$B/v1/cas/refused"

  say "[$p] set-at of an @-prefixed name is refused inside the atomic frame"
  code "[$p] deploy resv:probe" 201 -X POST -H 'Content-Type: text/javascript' \
    --data-binary "$RESV" "$B/v1/modules?verb=resv:probe&kind=action&lang=text/javascript&$WALL"
  body "[$p] the guest sees forbidden" "forbidden" -X POST --data-binary 'go' "$B/v1/resv:probe"
  body "[$p] the bound write committed" '"a":"1"' "$B/v1/resv"
  code "[$p] the refused @x created no object (404)" 404 "$B/v1/o/2"
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
[ -f "$JS_RUNNER" ] || { echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0; }

say "Default host advertises conditional (no behavior change)"
start_host || exit 1
body "discovery advertises conditional" '"consistency":"conditional"' "$B/.well-known/restact"
# (7) default env: object-cas still advertised, obj.setAtIf still byte-identical.
body "default host still advertises object-cas" '"object-cas"' "$B/.well-known/restact"
code "[default] deploy cas:swap" 201 -X POST -H 'Content-Type: text/javascript' \
  --data-binary "$CAS_SWAP" "$B/v1/modules?verb=cas:swap&kind=action&lang=text/javascript&$WALL"
body "[default] CAS create-if-absent"    "ok"  -X POST --data '{"exp":null,"val":"A"}' "$B/v1/cas:swap"
body "[default] cas/slot is A"           '"v":"A"' "$B/v1/cas/slot"
body "[default] CAS matching-value swap" "ok"  -X POST --data '{"exp":"A","val":"B"}' "$B/v1/cas:swap"
code "[default] CAS stale expected still 412" 412 -X POST --data '{"exp":"A","val":"C"}' "$B/v1/cas:swap"

say "Atomic-invocation, in-process backend"
start_host RESTACT_CONSISTENCY=atomic-invocation || exit 1
body "discovery advertises atomic-invocation" '"consistency":"atomic-invocation"' "$B/.well-known/restact"
# (6) the withdrawn token: same seam as the "consistency" field, so the advert
# can't drift from the runtime refusal below.
g="$(curl -gs "$B/.well-known/restact")"
case "$g" in
  *'"object-cas"'*) bad "[inproc] atomic-invocation discovery must OMIT object-cas: $g" ;;
  *) ok "[inproc] atomic-invocation discovery omits object-cas" ;;
esac
body "[inproc] atomic-conditional is unaffected" '"atomic-conditional"' "$B/.well-known/restact"
matrix "inproc"

say "Atomic-invocation under process isolation (the env reaches the worker)"
start_host RESTACT_CONSISTENCY=atomic-invocation RESTACT_ISOLATION=process || exit 1
g="$(curl -gs "$B/.well-known/restact")"
case "$g" in
  *'"object-cas"'*) bad "[isolation] atomic-invocation discovery must OMIT object-cas: $g" ;;
  *) ok "[isolation] atomic-invocation discovery omits object-cas" ;;
esac
matrix "isolation"


# restact#407 (ADR-0112 amendment): under atomic-invocation the bound snapshot and the
# foreign get-at buffer must gate an inherited value at the HOLDER, not at the child bob is
# only the pending creator of. RESTACT_OBJECT_BINDING=implicit lets bob create the child.
inherit_leg() {
  local m="$1"
  local A=(-H "Authorization: Bearer $(mint alice)")
  local BOB=(-H "Authorization: Bearer $(mint bob)")
  local JS=(-X POST -H 'Content-Type: text/javascript')
  local PROPS='{"dataProperties":[{"name":"sec","inherit":true,"acl":{"read":["owner"],"write":["owner"]}},{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]}'
  say "[$m] Inherited values are gated at the holder (restact#407)"
  code "[$m] alice deploys ih:decl"        201 "${A[@]}" "${JS[@]}" --data-binary 'function invoke(i){ return "decl"; }' "$B/v1/modules?verb=ih:decl&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$m] alice declares sec/pub"        204 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d "$PROPS" "$B/v1/ih:decl/props"
  code "[$m] alice stores the holder"       201 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d '{"sec":"S3CRET","pub":"OPEN"}' "$B/v1/ih"
  code "[$m] alice deploys ih/{id}:rd"      201 "${A[@]}" "${JS[@]}" --data-binary 'function invoke(i){ var s=obj.get("sec"); obj.set("touched","1"); return String(s); }' "$B/v1/modules?verb=ih/{id}:rd&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$m] alice declares the probe's members" 204 "${A[@]}" -X PUT -H 'Content-Type: application/json' -d "$PROPS" "$B/v1/ih/{id}:rd/props"
  code "[$m] alice deploys ihx:go"          201 "${A[@]}" "${JS[@]}" --data-binary 'function invoke(i){ obj.setAt("ih/9","x","1"); return String(obj.getAt("ih/9","sec")); }' "$B/v1/modules?verb=ihx:go&kind=action&exec=public&lang=text/javascript&$WALL"

  nbody "[$m] bob: bound get sec on the pending child hides the holder's value" 'S3CRET' "${BOB[@]}" -X POST "$B/v1/ih/7:rd"
  body  "[$m] the writing invocation committed (alice sees touched)" 'touched' "${A[@]}" "$B/v1/ih/7"
  # One call, so the status and the body come from the invocation that creates ih/9: a second
  # call would read an object bob already owns, not the pending create.
  local out st
  out="$(curl -gs -w '\n%{http_code}' "${BOB[@]}" -X POST "$B/v1/ihx:go")"
  st="${out##*$'\n'}"; out="${out%$'\n'*}"
  if [ "$st" = 200 ] && [[ "$out" != *S3CRET* ]]; then
    ok "[$m] bob: foreign get-at on a child he is creating hides the holder's value"
  else
    bad "[$m] bob: foreign get-at on a child he is creating hides the holder's value (HTTP $st): $out"
  fi
}

SECRET="atomic-inherit-secret-$$-padding-to-32-bytes"
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { local sub="$1" exp h p sig; exp=$(( $(date +%s) + 3600 ));
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"; }

if command -v openssl >/dev/null 2>&1; then
  say "Atomic-invocation + HS256, in-process: inherited values gated at the holder"
  start_host RESTACT_CONSISTENCY=atomic-invocation RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit && inherit_leg "inproc+auth"
  say "Atomic-invocation + HS256, process isolation: inherited values gated at the holder"
  start_host RESTACT_CONSISTENCY=atomic-invocation RESTACT_ISOLATION=process RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit && inherit_leg "isolation+auth"
else
  echo "skip: inherit-gate legs need openssl to mint JWTs"
fi

# A verb's `set-at` on an object its caller may not read is answered as on an absent target
# (not-found, no sub-verb wording); a reader without write access gets `forbidden`. Both
# consistency levels, both backends. Governed creation makes a non-reader's write to an absent
# child of an unreadable anchor the not-found baseline.
write_leg() {
  local m="$1"
  local A=(-H "Authorization: Bearer $(mint alice)")
  local BOB=(-H "Authorization: Bearer $(mint bob)")
  local JSON=(-X PUT -H 'Content-Type: application/json')
  local SRC='function invoke(i){ try { obj.setAt(String(i),"x","y"); return "wrote"; } catch(e){ return "refused:"+String((e&&e.message)||e); } }'
  say "[$m] A verb's write to an unreadable object is answered as to an absent one"
  code "[$m] alice marks the owner-only anchor" 201 "${A[@]}" "${JSON[@]}" -d '{"$policy":{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}}' "$B/v1/ws"
  code "[$m] alice stores ws/priv"   201 "${A[@]}" "${JSON[@]}" -d '{"k":"v"}' "$B/v1/ws/priv"
  code "[$m] alice stores ws/shared (bob may read)" 201 "${A[@]}" "${JSON[@]}" -d '{"k":"v","$policy":{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}}' "$B/v1/ws/shared"
  code "[$m] alice deploys vt:w" 201 "${A[@]}" -X POST -H 'Content-Type: text/javascript' --data-binary "$SRC" "$B/v1/modules?verb=vt:w&kind=action&exec=public&lang=text/javascript&$WALL"
  body "[$m] the owner may write ws/priv" "wrote" "${A[@]}" -X POST --data-binary 'ws/priv' "$B/v1/vt:w"
  local absent unread shared
  absent="$(curl -gs "${BOB[@]}" -X POST --data-binary 'ws/ghost' "$B/v1/vt:w")"
  unread="$(curl -gs "${BOB[@]}" -X POST --data-binary 'ws/priv' "$B/v1/vt:w")"
  shared="$(curl -gs "${BOB[@]}" -X POST --data-binary 'ws/shared' "$B/v1/vt:w")"
  case "$absent" in *refused:*not-found*) ok "[$m] the absent target is refused not-found";; *) bad "[$m] absent target: $absent";; esac
  [ "$unread" = "$absent" ] && ok "[$m] an unreadable target is answered as the absent one" \
    || bad "[$m] unreadable target answered '$unread', absent target '$absent'"
  case "$unread" in *sub-verb*|*deployed*) bad "[$m] an object write's not-found names sub-verbs: $unread";; *) ok "[$m] no sub-verb wording";; esac
  case "$shared" in *forbidden*) ok "[$m] a reader without write access is forbidden";; *) bad "[$m] readable target: $shared";; esac
}

if command -v openssl >/dev/null 2>&1; then
  for lvl in conditional atomic-invocation; do
    say "Verb write on an unreadable object ($lvl), in-process"
    start_host RESTACT_CONSISTENCY=$lvl RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_POLICY_INHERITANCE=1 RESTACT_GOVERNED_CREATION=1 && write_leg "inproc+$lvl"
    say "Verb write on an unreadable object ($lvl), process isolation"
    start_host RESTACT_CONSISTENCY=$lvl RESTACT_ISOLATION=process RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_POLICY_INHERITANCE=1 RESTACT_GOVERNED_CREATION=1 && write_leg "isolation+$lvl"
  done
fi

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
