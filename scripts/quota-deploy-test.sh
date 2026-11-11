#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# A deploy the host refuses after it has spent validation work (compile, link, the validation
# run) is charged to the uploader's quota like an accepted one, in the same bucket (restact#541).
# A request refused before any work (auth, malformed, wrong media type) is free.
#
# RESTACT_QUOTA_FUEL=150000000 is three flat deploy charges (50M each): a principal whose deploys
# keep failing must reach the over-quota refusal within a handful of attempts. Both backends.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

run_dir_init quota-deploy
LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
SECRET="test-secret-$$-padding-to-32-bytes"
JSH='Content-Type: text/javascript'
WASMH='Content-Type: application/wasm'
B=localhost:$RESTACT_TEST_PORT
ZERO_SHA=0000000000000000000000000000000000000000000000000000000000000000
WALL=wall_ms=30000
CAP="${QD_FUEL_CAP:-150000000}"
PASS=0; FAIL=0; HOST=

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
cleanup() { local rc=$?; [ -n "$HOST" ] && kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; run_dir_finish "$rc"; }
trap cleanup EXIT
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to mint JWTs"; exit 2; }
[ -f "$JS_RUNNER" ] || { echo "this test needs the JS runner ($JS_RUNNER); run scripts/build-js-runner.sh"; exit 2; }

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}
status() { curl -gs -o /dev/null -w '%{http_code}' "$@"; }
code() { # code <desc> <want> <curl-args...>
  local desc="$1" want="$2"; shift 2
  local c; c="$(status "$@")"
  [ "$c" = "$want" ] && ok "$desc (HTTP $c)" || bad "$desc — wanted $want, got $c"
}

start_host() { # start_host <quota-fuel|none> [KEY=VAL env...]
  local cap="$1"; shift
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  QD_DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-quota-deploy.XXXXXX")"
  local q=(); [ "$cap" != none ] && q=(RESTACT_QUOTA_FUEL="$cap")
  env RESTACT_DATA_DIR="$QD_DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit \
      "${q[@]}" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# until_429 <desc> <want-attempt> <first-status-want-regex> <curl-args...>: repeat a failing request.
# The first answer must be the validation refusal (proving the request reached the work, so a later
# route or status change breaks this loudly), and the 429 must arrive on EXACTLY attempt <want-attempt>.
# Every refused attempt is debited the flat deploy charge (50M; a source that fails to parse consumes
# far less fuel than that, so the floor applies), and the cap is 150M, so the cap is reached after
# (3 - debits already on the principal) refusals and the next attempt is the 429. Hence 4 for a
# principal with a clean slate, 3 after one earlier accepted deploy, 2 after two.
until_429() {
  local desc="$1" want="$2" firstre="$3"; shift 3
  local i c first=""
  for i in $(seq 1 $((want + 2))); do
    c="$(status "$@")"
    [ -z "$first" ] && first="$c"
    [ "$c" = 429 ] && break
  done
  if ! printf '%s' "$first" | grep -Eq "^($firstre)$"; then
    bad "$desc — the first attempt should be a validation refusal ($firstre), got $first"
  elif [ "$c" = 429 ] && [ "$i" -eq "$want" ]; then
    ok "$desc (first $first, over-quota 429 on attempt $i)"
  else
    bad "$desc — wanted the 429 on attempt $want after a $firstre first answer, last was $c on attempt $i"
  fi
}

matrix() { # matrix <label> [KEY=VAL env...]
  local p="$1"; shift
  local Al="Authorization: Bearer $(mint alice)" Bo="Authorization: Bearer $(mint bob)" Ca="Authorization: Bearer $(mint carol)" Da="Authorization: Bearer $(mint dave)"
  start_host "$CAP" "$@" || return 1
  local BADJS='function invoke(i){ return ; ((( }' GOODJS='function invoke(i){ return "pong"; }'
  local FIRST='400|415|422|503'

  # An invalid wasm component fails validation after the host has spent work on it.
  until_429 "[$p] repeated invalid-component deploys by alice reach the over-quota refusal" 4 "$FIRST" \
    -X POST -H "$Al" -H "$WASMH" --data-binary 'not a wasm component' "$B/v1/modules?verb=qa:op&$WALL"
  # The refusal is the quota's, not a general one: alice is shut out of a valid deploy too.
  code "[$p] alice, over quota from failed deploys, is refused a valid deploy" 429 \
    -X POST -H "$Al" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qa2:op&kind=action&exec=public&lang=text/javascript&$WALL"
  # Per principal: bob is untouched.
  code "[$p] bob's quota is separate: a valid deploy still lands" 201 \
    -X POST -H "$Bo" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=bobok:op&kind=action&exec=public&lang=text/javascript&$WALL"

  # A source deploy whose source does not compile.
  until_429 "[$p] repeated failing source deploys by bob reach the over-quota refusal" 3 "$FIRST" \
    -X POST -H "$Bo" -H "$JSH" --data-binary "$BADJS" "$B/v1/modules?verb=qb:op&kind=action&exec=public&lang=text/javascript&$WALL"

  # A code replace that fails validation.
  code "[$p] carol deploys a verb (control)" 201 \
    -X POST -H "$Ca" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qc:op&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] control: a valid code replace by carol lands" 204 \
    -X PUT -H "$Ca" -H "$JSH" --data-binary "$GOODJS" "$B/v1/qc:op/code"
  until_429 "[$p] repeated failing code replaces by carol reach the over-quota refusal" 2 "$FIRST" \
    -X PUT -H "$Ca" -H "$JSH" --data-binary "$BADJS" "$B/v1/qc:op/code"

  # A refusal decided AFTER validation ran is charged too. Each principal below starts clean, so the
  # 429 lands on attempt 4 (three debits reach the cap), except where an earlier accepted deploy counts.
  local Ev="Authorization: Bearer $(mint eve)" Fr="Authorization: Bearer $(mint frank)" Mal="Authorization: Bearer $(mint mallory)" Gr="Authorization: Bearer $(mint grace)"
  # A stale If-Match on a code replace is a 412 decided after the replacement was validated.
  code "[$p] frank deploys a verb (control)" 201 \
    -X POST -H "$Fr" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qf:op&kind=action&exec=public&lang=text/javascript&$WALL"
  until_429 "[$p] a code replace with a stale If-Match is charged" 3 '412' \
    -X PUT -H "$Fr" -H "$JSH" -H 'If-Match: "stale"' --data-binary "$GOODJS" "$B/v1/qf:op/code"
  # A non-owner redeploy over carol's verb is a 403 decided after the upload was validated.
  until_429 "[$p] a non-writer POST over someone else's verb is charged" 4 '403' \
    -X POST -H "$Mal" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qc:op&kind=action&exec=public&lang=text/javascript&$WALL"
  # An accepted rollback is debited like a deploy: two deploys and a rollback reach the cap.
  local V1='function invoke(i){ return "one"; }' V2='function invoke(i){ return "two"; }' hist runner v1sha
  code "[$p] grace deploys v1" 201 \
    -X POST -H "$Gr" -H "$JSH" --data-binary "$V1" "$B/v1/modules?verb=qg:op&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] grace deploys v2 over v1" 201 \
    -X POST -H "$Gr" -H "$JSH" --data-binary "$V2" "$B/v1/modules?verb=qg:op&kind=action&exec=public&lang=text/javascript&$WALL"
  # The history entry for v1 names the rollback target: the runner's hash and v1's source hash.
  hist="$(curl -gs -H "$Gr" "$B/v1/qg:op/history" | sed -n 's/.*"history":\[{[^]]*"sha256":"\([0-9a-f]*\)","sourceMediaType":"[^"]*","sourceSha256":"\([0-9a-f]*\)".*/\1 \2/p')"
  runner="${hist% *}"; v1sha="${hist#* }"
  code "[$p] grace rolls back to v1 (accepted)" 204 \
    -X POST -H "$Gr" -H 'Content-Type: application/json' --data-binary "{\"sha256\":\"$runner\",\"sourceSha256\":\"$v1sha\",\"sourceMediaType\":\"text/javascript\"}" "$B/v1/qg:op/rollback"
  code "[$p] the rollback was debited: grace is at the cap" 429 \
    -X POST -H "$Gr" -H "$JSH" --data-binary "$V1" "$B/v1/modules?verb=qg2:op&kind=action&exec=public&lang=text/javascript&$WALL"
  # A rollback refused before validation (a triple that is not in the history of an EXISTING verb)
  # is free: ken deploys once (50M), sends eight such rollbacks, and still has exactly two more deploys.
  local Ke="Authorization: Bearer $(mint ken)" ZERO='{"sha256":"0000000000000000000000000000000000000000000000000000000000000000"}' k
  code "[$p] ken deploys a verb (control)" 201 \
    -X POST -H "$Ke" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qk:op&kind=action&exec=public&lang=text/javascript&$WALL"
  for k in $(seq 1 8); do
    c="$(status -X POST -H "$Ke" -H 'Content-Type: application/json' --data-binary "$ZERO" "$B/v1/qk:op/rollback")"
    [ "$c" = 409 ] || { bad "[$p] a rollback to a triple not in the history should be 409, attempt $k got $c"; break; }
  done
  [ "$k" = 8 ] && [ "$c" = 409 ] && ok "[$p] eight rollbacks to an unknown triple are each 409"
  code "[$p] ken's quota is untouched by them: second deploy" 201 \
    -X POST -H "$Ke" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qk2:op&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] ken's third deploy reaches the cap exactly (three debits in all)" 201 \
    -X POST -H "$Ke" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qk3:op&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] ken's next deploy is the 429" 429 \
    -X POST -H "$Ke" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qk4:op&kind=action&exec=public&lang=text/javascript&$WALL"

  # A policy write re-validates the stored source, so it is debited and refused over quota.
  local Ha="Authorization: Bearer $(mint hank)" POL='{"execute":"public"}'
  code "[$p] hank deploys a verb (50M)" 201 \
    -X POST -H "$Ha" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qh:op&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] hank's first policy write lands (100M)" 204 -X PUT -H "$Ha" -H 'Content-Type: application/json' --data-binary "$POL" "$B/v1/qh:op/policy"
  code "[$p] hank's second policy write lands (150M, the cap)" 204 -X PUT -H "$Ha" -H 'Content-Type: application/json' --data-binary "$POL" "$B/v1/qh:op/policy"
  code "[$p] the policy writes were debited: hank's next deploy is 429" 429 \
    -X POST -H "$Ha" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qh2:op&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] and hank's next policy write is refused over quota" 429 -X PUT -H "$Ha" -H 'Content-Type: application/json' --data-binary "$POL" "$B/v1/qh:op/policy"

  # The charge is the fuel consumed when that exceeds the flat cost: one large source that fails to
  # parse consumes about 90M here (more than the 50M floor, less than the 150M cap), so two refusals
  # reach the cap and the 429 is on attempt 3; a flat 50M charge would need three, giving 4.
  local Iv="Authorization: Bearer $(mint ivan)" BIGF="$QD_DATA/big.js"
  { echo 'function invoke(i){ return 1; }'; yes 'var aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa = [1,2,3,4,5,6,7,8,9];' | head -c 245000; echo '((('; } > "$BIGF"
  until_429 "[$p] a large failing source is charged its consumed fuel" 3 '422|503' \
    -X POST -H "$Iv" -H "$JSH" --data-binary "@$BIGF" "$B/v1/modules?verb=qi:op&kind=action&exec=public&lang=text/javascript&$WALL"

  # Free refusals: no credential, and a malformed If-Match, never reach the quota however often sent.
  local An_bad=0 Ju="Authorization: Bearer $(mint judy)" n2 a1 a2 j1
  for n2 in $(seq 1 8); do
    a1="$(status -X POST -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qa:op&kind=action&lang=text/javascript&$WALL")"
    a2="$(status -X PUT -H "$JSH" --data-binary "$BADJS" "$B/v1/qc:op/code")"
    j1="$(status -X POST -H "$Ju" -H "$JSH" -H 'If-Match: "x"' --data-binary "$GOODJS" "$B/v1/modules?verb=qj:op&kind=action&exec=public&lang=text/javascript&$WALL")"
    [ "$a1" = 401 ] && [ "$a2" = 401 ] && [ "$j1" = 400 ] || An_bad=1
  done
  # (The two anonymous rows pin the response ORDER, 401 before anything else; the quota is proved
  # by the junk If-Match rows and the no-auth host below.)
  [ "$An_bad" = 0 ] && ok "[$p] 8 anonymous deploys, 8 anonymous code replaces (401) and 8 junk If-Match POSTs (400) are all refused as such, never 429" || bad "[$p] a credential-less or malformed-precondition request was not a plain 401/400 (last $a1 $a2 $j1)"
  # A non-ASCII If-Match on a code replace and on a rollback is a 400 with no validation run. The
  # rollback names leo's REAL history entry (deploy, replace once, roll back to the first version),
  # so only the header, not a missing entry, can be what refuses it.
  local Lo="Authorization: Bearer $(mint leo)" lo_bad=0 lo_c lo_r lo_h lo_runner lo_v1
  code "[$p] leo deploys a verb (50M)" 201 \
    -X POST -H "$Lo" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=ql:op&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] leo replaces its code once (100M)" 204 \
    -X PUT -H "$Lo" -H "$JSH" --data-binary 'function invoke(i){ return "v2"; }' "$B/v1/ql:op/code"
  lo_h="$(curl -gs -H "$Lo" "$B/v1/ql:op/history" | sed -n 's/.*"history":\[{[^]]*"sha256":"\([0-9a-f]*\)","sourceMediaType":"[^"]*","sourceSha256":"\([0-9a-f]*\)".*/\1 \2/p')"
  lo_runner="${lo_h% *}"; lo_v1="${lo_h#* }"
  [ -n "$lo_runner" ] && [ -n "$lo_v1" ] && ok "[$p] leo's first version is in its history" || bad "[$p] leo's history entry was not found"
  for n2 in $(seq 1 8); do
    lo_c="$(status -X PUT -H "$Lo" -H "$JSH" -H $'If-Match: \xe9' --data-binary "$GOODJS" "$B/v1/ql:op/code")"
    lo_r="$(status -X POST -H "$Lo" -H 'Content-Type: application/json' -H $'If-Match: \xe9' --data-binary "{\"sha256\":\"$lo_runner\",\"sourceSha256\":\"$lo_v1\",\"sourceMediaType\":\"text/javascript\"}" "$B/v1/ql:op/rollback")"
    [ "$lo_c" = 400 ] && [ "$lo_r" = 400 ] || lo_bad=1
  done
  [ "$lo_bad" = 0 ] && ok "[$p] 8 malformed If-Match code replaces and 8 rollbacks to a real entry are each 400" || bad "[$p] a malformed If-Match was not a plain 400 (last $lo_c $lo_r)"
  code "[$p] leo's next deploy still lands: nothing was charged (150M, the cap)" 201 \
    -X POST -H "$Lo" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=ql2:op&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] and the one after is the 429" 429 \
    -X POST -H "$Lo" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=ql3:op&kind=action&exec=public&lang=text/javascript&$WALL"
  code "[$p] judy, whose junk If-Match requests cost nothing, still has her whole quota" 201 \
    -X POST -H "$Ju" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qj2:op&kind=action&exec=public&lang=text/javascript&$WALL"

  # Refusals before any work cost nothing: dave sends many of them and can still deploy.
  local n bad_seen=0
  for n in $(seq 1 12); do
    c1="$(status -X POST -H "$Da" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?kind=action&lang=text/javascript")"      # no verb: malformed
    c2="$(status -X POST -H "$Da" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qd:op&kind=action&lang=text/x-nothing")"      # unsupported source language (the host reads `lang`, not Content-Type)
    c3="$(status -X POST -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qd:op&kind=action&lang=text/javascript")"     # no credential
    [ "$n" = 1 ] && { echo "    pre-work answers: $c1 $c2 $c3"
      printf '%s' "$c1" | grep -Eq '^(400|422)$' || bad "[$p] a deploy with no verb should be a 400, got $c1"
      printf '%s' "$c2" | grep -Eq '^(400|415)$' || bad "[$p] an unsupported media type should be refused 400/415, got $c2"
      [ "$c3" = 401 ] || bad "[$p] a deploy with no credential should be 401, got $c3"; }
    { [ "$c1" = 429 ] || [ "$c2" = 429 ] || [ "$c3" = 429 ]; } && bad_seen=1
  done
  [ "$bad_seen" = 0 ] && ok "[$p] 36 refusals before any work never reach the quota" || bad "[$p] a refusal before any work was quota-limited"
  code "[$p] dave, who sent them, can still deploy (nothing was debited)" 201 \
    -X POST -H "$Da" -H "$JSH" --data-binary "$GOODJS" "$B/v1/modules?verb=qd:op&kind=action&exec=public&lang=text/javascript&$WALL"
  rm -rf "$QD_DATA"
}

noauth_anonymous() { # on a host with no auth configured, a credential-less refusal is free too
  local p="$1"; shift
  local Al="Authorization: Bearer $(mint alice)" n c bad_seen=0
  start_host none "$@" || return 1
  code "[$p] alice deploys a verb on an authenticated host" 201 \
    -X POST -H "$Al" -H "$JSH" --data-binary 'function invoke(i){ return "x"; }' "$B/v1/modules?verb=qz:op&kind=action&lang=text/javascript&$WALL"
  # Restart on the same data directory with no secret (no auth) and a quota: the verb is owned by
  # alice, so an anonymous redeploy is answered 401 by the write gate.
  kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  env RESTACT_DATA_DIR="$QD_DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_OBJECT_BINDING=implicit \
      RESTACT_QUOTA_FUEL="$CAP" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  for n in $(seq 1 8); do
    c="$(status -X POST -H "$JSH" --data-binary 'function invoke(i){ return "y"; }' "$B/v1/modules?verb=qz:op&kind=action&lang=text/javascript&$WALL")"
    [ "$c" = 401 ] || bad_seen=1
  done
  [ "$bad_seen" = 0 ] && ok "[$p] 8 anonymous redeploys over another owner's verb on a no-auth host are each 401, never 429" || bad "[$p] an anonymous refusal was not a plain 401 (last $c)"
  code "[$p] the shared anonymous tenant is untouched: an anonymous deploy of a new verb lands" 201 \
    -X POST -H "$JSH" --data-binary 'function invoke(i){ return "z"; }' "$B/v1/modules?verb=qz2:op&kind=action&lang=text/javascript&$WALL"
  rm -rf "$QD_DATA"
}

control_no_quota() { # with no quota configured a failing deploy is never quota-limited
  local p="$1"; shift
  local Al="Authorization: Bearer $(mint alice)" n c worst=0
  start_host none "$@" || return 1
  local first
  first="$(status -X POST -H "$Al" -H "$WASMH" --data-binary 'not a wasm component' "$B/v1/modules?verb=qn:op&$WALL")"
  case "$first" in 400|415|422|503) ok "[$p] control: the failing deploy is a validation refusal ($first)";; *) bad "[$p] control: expected a validation refusal, got $first";; esac
  for n in $(seq 1 10); do
    c="$(status -X POST -H "$Al" -H "$WASMH" --data-binary 'not a wasm component' "$B/v1/modules?verb=qn:op&$WALL")"
    [ "$c" = 429 ] && worst=1
  done
  [ "$worst" = 0 ] && ok "[$p] no quota configured: failing deploys are never limited" || bad "[$p] no quota configured but a failing deploy was 429"
  rm -rf "$QD_DATA"
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }

say "Failed deploys are debited: in-process backend"
matrix "deploy-inproc"
say "Failed deploys are debited: process isolation"
matrix "deploy-iso" RESTACT_ISOLATION=process
grep -q 'per-request worker process' "$LOG" && ok "[deploy-iso] worker isolation enabled" || bad "[deploy-iso] isolation not enabled (see $LOG)"
say "No auth configured: anonymous refusals are free"
noauth_anonymous "noauth-inproc"
noauth_anonymous "noauth-iso" RESTACT_ISOLATION=process
say "No quota configured: in-process backend"
control_no_quota "noquota-inproc"
say "No quota configured: process isolation"
control_no_quota "noquota-iso" RESTACT_ISOLATION=process

echo
say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
