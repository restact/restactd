#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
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
#       (and only that one) in `Restact-Read-Set`.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"  # the pinned toolchain (rust-toolchain.toml), any host triple
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 408 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; LOG="${TMPDIR:-/tmp}/restact-object-parity.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
UIJSON=application/vnd.restact.ui%2Bjson

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; }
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
    --data "$props" "$B/v1/$route/props"
}

P448='[{"name":"editor","acl":{"read":["public"],"write":["public"]}},{"name":"doc","acl":{"read":["public"],"write":["prop:editor"]}}]'
TWO='function invoke(i){ var out=[]; if (String(i)!=="solo") { try { obj.set("editor","bob"); out.push("editor:ok"); } catch(e){ out.push("editor:refused"); } }
  try { obj.set("doc", String(i)==="solo" ? "by-alice" : "x"); out.push("doc:ok"); } catch(e){ out.push("doc:refused"); } return out.join(","); }'
P451='[{"name":"sec","inherit":true,"acl":{"read":["owner"],"write":["owner"]}},{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]'
RD='function invoke(i){ return String(obj.get("sec"))+"|"+String(obj.get("pub")); }'
PPUB='[{"name":"pub","inherit":true,"acl":{"read":["public"],"write":["owner"]}}]'
VIEW='function invoke(i){ return JSON.stringify({v: obj.get("pub")}); }'

matrix() {
  local p="$1" A B_ AH BH
  A="$(mint alice)"; B_="$(mint bob)"
  AH=(-H "Authorization: Bearer $A"); BH=(-H "Authorization: Bearer $B_")
  local J=(-H 'Content-Type: application/json')

  say "[$p] (1) call-time prop: check agrees with the commit"
  deploy "$A" "dd:decl" action 'function invoke(i){ return "d"; }' "$P448"
  code "[$p] alice seeds dd/1" 204 "${AH[@]}" -X PUT "${J[@]}" --data '{"editor":"alice","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}' "$B/v1/dd/1"
  code "[$p] alice seeds dd/1 doc" 204 "${AH[@]}" -X PUT "${J[@]}" --data '{"doc":"orig"}' "$B/v1/dd/1"
  deploy "$A" 'dd/{id}:two' action "$TWO" "$P448"
  # One invocation only: its editor write lands, so a second would legitimately admit doc.
  local R; R="$(curl -gs "${BH[@]}" -X POST "$B/v1/dd/1:two")"
  case "$R" in *editor:ok*) ok "[$p] bob may set editor";; *) bad "[$p] bob may set editor — got '$R'";; esac
  case "$R" in *doc:refused*) ok "[$p] the guest is refused on doc at the call";; *) bad "[$p] the guest was not refused on doc — got '$R'";; esac
  body  "[$p] doc did not land" '"doc":"orig"' "${AH[@]}" "$B/v1/dd/1"
  code "[$p] alice seeds dd/3" 204 "${AH[@]}" -X PUT "${J[@]}" --data '{"editor":"alice","$policy":{"write":["public"]}}' "$B/v1/dd/3"
  code "[$p] alice seeds dd/3 doc" 204 "${AH[@]}" -X PUT "${J[@]}" --data '{"doc":"orig"}' "$B/v1/dd/3"
  body  "[$p] control: the stored editor sets doc" 'doc:ok' "${AH[@]}" -X POST --data solo "$B/v1/dd/3:two"
  body  "[$p] control: and it landed" 'by-alice' "${AH[@]}" "$B/v1/dd/3"

  say "[$p] (2) bound get inherits a member only another verb declares"
  deploy "$A" "ih:decl" action 'function invoke(i){ return "d"; }' "$P451"
  code "[$p] alice seeds the holder ih" 204 "${AH[@]}" -X PUT "${J[@]}" --data '{"sec":"S3CRET","pub":"OPEN"}' "$B/v1/ih"
  deploy "$A" 'ih/{id}:rd' action "$RD" '[{"name":"unrelated"}]'
  code "[$p] alice seeds the child ih/7" 204 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"1"}' "$B/v1/ih/7"
  body  "[$p] vacuity: the data plane shows bob the public inherited value" 'OPEN' "${BH[@]}" "$B/v1/ih/7"
  body  "[$p] bob's bound get inherits the public member (existing child)" 'OPEN' "${BH[@]}" -X POST "$B/v1/ih/7:rd"
  body  "[$p] bob's bound get inherits the public member (absent child)"   'OPEN' "${BH[@]}" -X POST "$B/v1/ih/8:rd"
  nbody "[$p] bob never reads the owner-only holder member" 'S3CRET' "${BH[@]}" -X POST "$B/v1/ih/7:rd"
  body  "[$p] alice reads the owner-only holder member" 'S3CRET' "${AH[@]}" -X POST "$B/v1/ih/7:rd"

  # The read set does not cross to the isolation worker (request.rs), so this leg is in-process only.
  case "$p" in isolation/*) return;; esac
  say "[$p] (3) the read set names the holder of an inherited value"
  deploy "$A" "rs:decl" action 'function invoke(i){ return "d"; }' "$PPUB"
  code "[$p] rs holds FAR"        204 "${AH[@]}" -X PUT "${J[@]}" --data '{"pub":"FAR"}'  "$B/v1/rs"
  code "[$p] rs/m holds NEAR"     204 "${AH[@]}" -X PUT "${J[@]}" --data '{"pub":"NEAR"}' "$B/v1/rs/m"
  code "[$p] rs/m/c holds no pub" 204 "${AH[@]}" -X PUT "${J[@]}" --data '{"x":"1"}'      "$B/v1/rs/m/c"
  deploy "$A" 'rs/m/c:view' function "$VIEW" "$PPUB" "&produces=$UIJSON"
  local hdrs rs
  hdrs="$(curl -gs -D - -o /dev/null "${AH[@]}" "$B/v1/rs/m/c:view")"
  rs="$(printf '%s' "$hdrs" | tr -d '\r' | sed -n 's/^[Rr]estact-[Rr]ead-[Ss]et: //p')"
  [ -n "$rs" ] && ok "[$p] the ui+json response carries a read set ($rs)" || bad "[$p] no Restact-Read-Set header: $hdrs"
  case ", $rs," in *", rs/m/c,"*) ok "[$p] the bound object is recorded";; *) bad "[$p] bound object missing from '$rs'";; esac
  case ", $rs," in *", rs/m,"*) ok "[$p] the holder that supplied the value is recorded";; *) bad "[$p] holder rs/m missing from '$rs'";; esac
  case ", $rs," in *", rs,"*) bad "[$p] a farther ancestor is recorded: '$rs'";; *) ok "[$p] only the supplying holder is recorded";; esac
}

for CONS in conditional atomic-invocation; do
  say "In-process backend, consistency=$CONS"
  start_host RESTACT_CONSISTENCY=$CONS || exit 1
  matrix "inproc/$CONS"
  say "Process isolation, consistency=$CONS"
  start_host RESTACT_ISOLATION=process RESTACT_CONSISTENCY=$CONS || exit 1
  matrix "isolation/$CONS"
done

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
