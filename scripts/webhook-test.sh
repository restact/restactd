#!/usr/bin/env bash
# shellcheck disable=SC1091,SC2015  # sourced libs are not followed; `cond && ok || bad` is the suites' idiom (ok never fails)
# Port knob + port-scoped cleanup: RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Webhook verification (ADR-0161 D17 to D21) over a real socket, on both executor backends (in-process and
# RESTACT_ISOLATION=process), each on a filesystem data directory with a file secrets mount and HS256 auth.
# Deliveries are signed here with `openssl dgst -hmac` over the scheme's signed bytes, never by the host.
# The verbs are JavaScript, so this suite needs the JS runner (RESTACT_REQUIRE_JS=1 fails without it).
#
#   deliveries    a valid github delivery runs once; its redelivery is an empty 200 with Restact-Webhook-Replay: 1
#                 and one write; a percent-encoded spelling of the route is the same identity
#   claims        a delivery while the first is running is 409; a 422 releases the claim; a disconnect mid-run
#                 then a resend is 409, and after the commit the resend is the replay (one write persists)
#   refusals      each 403 reason (github and slack), the inherited-route 403, the step-5 503s (byte-identical,
#                 Retry-After: 1), an unsigned request carrying Idempotency-Key
#   limits        413 over the router's 12 MiB, 413 over a lowered RESTACT_WEBHOOK_MAX_BODY_BYTES, a trickled
#                 body cut with 408 and its permits returned
#   audit         `webhook-audit:` lines carry the reason and never the signature or the key
#   rotation      a key rotated through the mount verifies at once, and the old key no longer does
#   durable       an accepted delivery is still a replay after a restart, and after a checkpoint and restore
#   quota         the boot line names the webhook account's default cap; a receiver past a lowered
#                 RESTACT_QUOTA_CALLS is 429 naming the account while the owner's own call is admitted
#   boot          the switch over an in-memory store refuses to start
#
# A verify-gated verb answers 501 (unsupported-feature) unless the host advertises the webhook-verification
# token, so the suite runs against a debug build with RESTACT_WEBHOOK_VERIFICATION on.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to sign deliveries and mint JWTs"; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "this test needs python3 for the trickled-body client"; exit 2; }

B=localhost:$RESTACT_TEST_PORT
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
JWT_SECRET="webhook-suite-secret-padding-to-32-bytes"
KEY="webhook-suite-key-one-padding-to-32-bytes"
KEY2="webhook-suite-key-two-padding-to-32-bytes"
SIGNED_ONLY="this route accepts only signed deliveries"
OWN_ROUTE="this verb accepts only signed deliveries at its own route"
PASS=0; FAIL=0; HOST=; DATA=; SECFILE=; NB=0; run_dir_init webhook; LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
chk() { [ "$2" = "$3" ] && ok "$1" || bad "$1: wanted '$3', got '$2'"; }
has() { case "$3" in *"$2"*) ok "$1";; *) bad "$1: no '$2' in: $(printf '%s' "$3" | head -c 300)";; esac; }
hasnt() { case "$3" in *"$2"*) bad "$1: found '$2'";; *) ok "$1";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port; }
cleanup()   { local rc=$?; stop_host; run_dir_finish "$rc"; }
trap cleanup EXIT

if [ ! -f "$JS_RUNNER" ]; then
  if [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then echo "FAIL: JS runner not built ($JS_RUNNER) but RESTACT_REQUIRE_JS=1: scripts/build-js-runner.sh" >&2; exit 1; fi
  echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0
fi

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }

# ---- tokens and signatures (openssl only) ---------------------------------------------------------------
b64() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
jwt() {
  local h p s
  h=$(printf '{"alg":"HS256","typ":"JWT"}' | b64); p=$(printf '{"sub":"%s","exp":%s}' "$1" "$(( $(date +%s) + 86400 ))" | b64)
  s=$(printf '%s.%s' "$h" "$p" | openssl dgst -sha256 -hmac "$JWT_SECRET" -binary | b64)
  printf '%s.%s.%s' "$h" "$p" "$s"
}
ALICE=$(jwt alice)

mac_of() { openssl dgst -sha256 -hmac "$1" "$2" | sed 's/^.*= //'; }       # mac_of KEY FILE -> 64 hex
gh_sig() { printf 'sha256=%s' "$(mac_of "$1" "$2")"; }                       # gh_sig KEY BODYFILE
slack_sig() { # slack_sig KEY TS BODYFILE: v0:<ts>:<body>
  { printf 'v0:%s:' "$2"; cat "$3"; } > "$RUN_DIR/signed"
  printf 'v0=%s' "$(mac_of "$1" "$RUN_DIR/signed")"
}
nb() { NB=$((NB+1)); BF="$RUN_DIR/body.$NB"; printf '{"d":%d,"run":"%s"}' "$NB" "$$" > "$BF"; }   # a fresh body in $BF

# ---- requests: RS status, RH lowercased headers, RB body, RBF body file ----------------------------------
dl() { # dl <path> <bodyfile> [curl args...]
  local p="$1" f="$2" id="$BASHPID"; shift 2
  RBF="$RUN_DIR/rb.$id"   # per process: a delivery held in a background subshell must not share the file
  RS="$(curl -gs --max-time 30 -o "$RBF" -D "$RUN_DIR/rh.$id" -w '%{http_code}' -X POST -H 'Content-Type: application/json' --data-binary @"$f" "$@" "$B$p")"
  RH="$(tr '[:upper:]' '[:lower:]' < "$RUN_DIR/rh.$id" | tr -d '\r')"; RB="$(cat "$RBF")"
}
ghdl() { dl "/act/$1" "$2" -H "x-hub-signature-256: $(gh_sig "${3:-$KEY}" "$2")" -H 'x-github-event: push'; }   # ghdl <route> <bodyfile> [key]
api() { # api <method> <path> [curl args...] -> body, newline, status
  local m="$1" p="$2"; shift 2
  curl -gs --max-time 30 -w '\n%{http_code}' -X "$m" -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' "$@" "$B$p"
}
status_of() { printf '%s' "${1##*$'\n'}"; }
expect_status() { chk "$1 (HTTP)" "$RS" "$2"; }
no_www() { case "$RH" in *www-authenticate*) bad "$1: a WWW-Authenticate field was sent";; *) ok "$1: no WWW-Authenticate";; esac; }
retry_after_1() { printf '%s\n' "$RH" | grep -qx 'retry-after: 1'; }
replay_hdr() { case "$RH" in *'restact-webhook-replay: 1'*) return 0;; *) return 1;; esac; }

verifiers() { printf '[{\\"route\\":\\"%s\\",\\"owner\\":\\"%s\\"}]' "$1" "$2"; }   # the member's text, escaped for a JSON string
put_secret() { # put_secret <name> <value> [<verifiers member text, already escaped>]
  local r
  if [ $# -ge 3 ]; then
    r="$(api PUT "/act/ws/1/secrets/$1" -d "{\"verifiers\":\"$3\"}")"
    case "$(status_of "$r")" in 2??) ;; *) bad "setup: PUT secret $1: $r"; return 1;; esac
  fi
  r="$(api POST "/act/ws/1/secrets/$1:seal" -d "{\"value\":\"$2\"}")"
  case "$(status_of "$r")" in 2??) return 0;; *) bad "setup: seal secret $1: $r"; return 1;; esac
}
# route <name> <scheme> <source> [extra deploy query]: the secret, then the verify-gated verb NAME:recv.
route() {
  local n="$1" scheme="$2" src="$3" extra="${4:-}" r q
  put_secret "$n" "$KEY" "$(verifiers "$n:recv" alice)" || return 1
  q="verb=$n:recv&kind=action&exec=public&http=true&verify=$scheme&verify_secret=ws/1/secrets/$n&llm=deny&lang=text/javascript&wall_ms=30000&runs_as=owner$extra"
  [ "$scheme" = github ] && q="$q&request_headers=x-github-event"
  r="$(curl -gs --max-time 30 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' --data-binary "$src" "$B/act/modules?$q")"
  [ "$(status_of "$r")" = 201 ] && return 0
  bad "setup: deploy $n:recv ($scheme): $r"; return 1
}
count() { # count <object> -> n (0 when none)
  local r n; r="$(api GET "/act/$1")"; n="$(printf '%s' "${r%$'\n'*}" | sed -n 's/.*"n":"\{0,1\}\([0-9][0-9]*\).*/\1/p')"; printf '%s' "${n:-0}"
}
wait_count() { local i; for i in $(seq 1 60); do [ "$(count "$1")" = "$2" ] && return 0; sleep 0.5; done; return 1; }
release() { api PUT "/act/$1" -d '{"release":"1"}' >/dev/null; }

RUN='function handle(i){ var n = Number(obj.get("n") || "0") + 1; obj.set("n", String(n)); return {status: 200, body: "ran:" + n}; }'
GATED='function handle(i){ var n = Number(obj.get("n") || "0"); if (String(obj.get("ok")) !== "1") { return {status: 422, body: "not yet"}; } obj.set("n", String(n + 1)); return {status: 200, body: "ran:" + (n + 1)}; }'
# A verb that spins until its own object holds release=1 (the cell writes it over the data plane), then commits like
# RUN. It reads the property live with getAt: a bound get is served from the invocation's snapshot. The spin is bounded by the deploy's wall_ms (30 s); every cell releases it within a few seconds.
# The spin must outlast the overlapping request on fuel as well as on the wall clock, or it dies with 429 cpu-budget
# first; 1e11 is bounded by wall_ms, and the cell releases it within seconds.
SPIN_FUEL='&fuel=100000000000'
SLOW='function handle(i){ for (;;) { if (String(obj.getAt(obj.path(), "release")) === "1") break; } var n = Number(obj.get("n") || "0") + 1; obj.set("n", String(n)); return {status: 200, body: "ran:" + n}; }'

start_host() { # start_host <iso: ''|process> [KEY=VAL...]: a fresh data directory
  local iso="$1"; shift
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-webhook.XXXXXX")"
  mkdir -p "$DATA/sec"; chmod 700 "$DATA/sec"; SECFILE="$DATA/sec/secrets.json"; printf '{}' > "$SECFILE"; chmod 600 "$SECFILE"
  mkdir "$DATA/store"
  launch_host "$iso" "$@"
}
restart_host() { stop_host; launch_host "$@"; }   # restart_host <iso> [KEY=VAL...]: the same store and secrets
launch_host() {
  local iso="$1"; shift
  local isoenv=(); [ -n "$iso" ] && isoenv=(RESTACT_ISOLATION=process)
  env RESTACT_JWT_SECRET="$JWT_SECRET" RESTACT_DATA_DIR="$DATA/store" RESTACT_SEED_DIRS= \
      RESTACT_SECRETS_URL="file:$SECFILE" RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' \
      RESTACT_WEBHOOK_VERIFICATION=on RESTACT_VERB_HTTP_HANDLERS=on RESTACT_OBJECT_BINDING=implicit \
      ${isoenv[@]+"${isoenv[@]}"} "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 600); do curl -sf "$B/healthz" >/dev/null 2>&1 && return 0; kill -0 "$HOST" 2>/dev/null || break; sleep 0.1; done
  bad "host failed to start (see $LOG)"; return 1
}

# ---- the main host: deliveries, claims, refusals, audit, rotation -----------------------------------------
main_cells() { # main_cells <label> <iso>
  local p="$1" iso="$2" r i
  start_host "$iso" || return 1

  say "[$p] a valid delivery runs once, its redelivery is the replay"
  route dv github "$RUN" || return 1
  nb; ghdl dv:recv "$BF"
  expect_status "[$p] a valid github delivery" 200; has "[$p] the verb ran" 'ran:1' "$RB"
  replay_hdr && bad "[$p] a first delivery is not a replay" || ok "[$p] the first delivery carries no replay header"
  ghdl dv:recv "$BF"
  expect_status "[$p] the same delivery again" 200
  [ ! -s "$RBF" ] && ok "[$p] the replay's body is empty" || bad "[$p] the replay's body must be empty, got '$RB'"
  replay_hdr && ok "[$p] the replay carries Restact-Webhook-Replay: 1" || bad "[$p] no Restact-Webhook-Replay: 1 in: $RH"
  chk "[$p] exactly one write persists" "$(count dv)" 1
  ghdl dv:recv "$BF"; chk "[$p] a third delivery is still the replay" "$RS" 200
  chk "[$p] ... and still one write" "$(count dv)" 1

  say "[$p] a percent-encoded spelling of the route is the same identity"
  route pc github "$RUN" || return 1
  nb; ghdl pc:recv "$BF"; expect_status "[$p] plain spelling runs" 200
  ghdl 'p%63:recv' "$BF"
  expect_status "[$p] the encoded spelling answers" 200
  replay_hdr && ok "[$p] the encoded spelling is answered as a replay" || bad "[$p] the encoded spelling must be the replay (no header in: $RH)"
  chk "[$p] ... and still one write" "$(count pc)" 1

  say "[$p] a delivery while the first is in flight is 409"
  route fl github "$SLOW" "$SPIN_FUEL" || return 1
  api PUT /act/fl -d '{"release":"0"}' >/dev/null
  nb; local flbody="$BF"
  rm -f "$RUN_DIR/first.status" "$RUN_DIR/first.body"   # the other executor mode's cell left them
  ( ghdl fl:recv "$flbody"; printf '%s' "$RS" > "$RUN_DIR/first.status"; cp "$RBF" "$RUN_DIR/first.body" ) &
  local p1=$!
  sleep 2
  ghdl fl:recv "$flbody"
  expect_status "[$p] a delivery while the first runs" 409
  has "[$p] the 409 is request-in-flight" '"restact_code":"request-in-flight"' "$RB"
  retry_after_1 && ok "[$p] ... with Retry-After: 1" || bad "[$p] no Retry-After: 1 in: $RH"
  [ ! -s "$RUN_DIR/first.status" ] && ok "[$p] the first delivery was still running (the hold was real)" || bad "[$p] the first delivery had already answered $(cat "$RUN_DIR/first.status"): the 409 proves nothing"
  release fl
  wait "$p1"
  chk "[$p] the first delivery commits" "$(cat "$RUN_DIR/first.status" 2>/dev/null)" 200
  ghdl fl:recv "$flbody"
  expect_status "[$p] after the commit the redelivery" 200
  replay_hdr && ok "[$p] ... is the replay" || bad "[$p] ... must carry the replay header: $RH"
  chk "[$p] exactly one write persists" "$(count fl)" 1

  say "[$p] a verify-gated route takes no query parameter (restactd#2206)"
  route qv github "$RUN" || return 1
  nb; local qvbody="$BF" okcode
  ghdl "qv:recv?x=1" "$qvbody"; expect_status "[$p] a correctly signed delivery carrying an undeclared parameter is 400" 400
  has "[$p] ... naming the parameter" "'x'" "$RB"
  ghdl qv:recv "$qvbody"; expect_status "[$p] the refused delivery claimed nothing: the same delivery without the parameter runs" 200
  has "[$p] ... and the verb ran once" 'ran:1' "$RB"
  ghdl "qv:recv?x=1" "$qvbody"; expect_status "[$p] a re-sent accepted delivery with an added parameter is 400, not the replay" 400
  replay_hdr && bad "[$p] the 400 must not carry the replay header: $RH" || ok "[$p] ... and it is not the replay"
  chk "[$p] the verb did not run again" "$(count qv)" 1
  nb; qvbody="$BF"
  dl /act/qv:recv "$qvbody" -H "x-hub-signature-256: sha256=$(printf '%064d' 0)" -H 'x-github-event: push'; okcode="$RS"
  dl "/act/qv:recv?x=1" "$qvbody" -H "x-hub-signature-256: sha256=$(printf '%064d' 0)" -H 'x-github-event: push'
  [ "$okcode" != 400 ] && chk "[$p] a bad signature is answered the same with or without a parameter (the signature comes first)" "$RS" "$okcode" || bad "[$p] control: a bad signature must not be 400 ($okcode)"
  for rq in tag '*'; do
    local dq; dq="$(curl -gs --max-time 30 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' --data-binary "$RUN" \
      "$B/act/modules?verb=qv:other&kind=action&exec=public&http=true&verify=github&verify_secret=ws/1/secrets/qv&lang=text/javascript&runs_as=owner&wall_ms=30000&request_query=$rq")"
    chk "[$p] verify with request_query=$rq is refused at deploy (400)" "$(status_of "$dq")" 400
    has "[$p] ... naming request_query" 'request_query' "$dq"
    has "[$p] ... and verify" 'verify' "$dq"
  done

  say "[$p] a 422 from the verb releases the claim"
  route rl github "$GATED" || return 1
  nb; ghdl rl:recv "$BF"; expect_status "[$p] the first delivery, the verb answering 422" 422
  ghdl rl:recv "$BF"; expect_status "[$p] the redelivery is not a 409 or a replay: it runs again and answers 422" 422
  api PUT /act/rl -d '{"ok":"1"}' >/dev/null
  ghdl rl:recv "$BF"; expect_status "[$p] once the verb accepts, the same delivery runs" 200
  has "[$p] ... the verb committed" 'ran:1' "$RB"
  ghdl rl:recv "$BF"; replay_hdr && ok "[$p] ... and then it is accepted (the replay)" || bad "[$p] the accepted delivery must replay: $RS $RH"
  chk "[$p] one write" "$(count rl)" 1

  say "[$p] a disconnect mid-run changes nothing"
  route dc github "$SLOW" "$SPIN_FUEL" || return 1
  api PUT /act/dc -d '{"release":"0"}' >/dev/null
  nb; local dcbody="$BF"
  curl -gs --max-time 2 -o /dev/null -X POST -H 'Content-Type: application/json' --data-binary @"$dcbody" \
    -H "x-hub-signature-256: $(gh_sig "$KEY" "$dcbody")" -H 'x-github-event: push' "$B/act/dc:recv" >/dev/null 2>&1
  local rc=$?
  [ "$rc" = 28 ] && ok "[$p] the first request was held until the client gave up (curl 28)" || bad "[$p] the first request must still be running when the client disconnects (curl exit $rc)"
  ghdl dc:recv "$dcbody"; expect_status "[$p] a resend after the disconnect, the verb still running" 409
  has "[$p] ... as request-in-flight" '"restact_code":"request-in-flight"' "$RB"
  release dc
  wait_count dc 1 && ok "[$p] the first run committed after the disconnect" || bad "[$p] the first run never committed"
  # The write is visible before the run records its outcome (under isolation the worker commits, then the server
  # accepts once the worker has exited), so a resend in between is still the 409 of a running delivery.
  for i in $(seq 1 40); do ghdl dc:recv "$dcbody"; [ "$RS" = 409 ] || break; sleep 0.25; done
  if [ "$RS" = 409 ]; then bad "[$p] after the commit a resend kept answering 409 (40 tries over 10 s): the first run never recorded its outcome"
  else
    expect_status "[$p] after the commit a resend (try $i)" 200
    replay_hdr && ok "[$p] ... is the replay" || bad "[$p] ... must carry the replay header: $RH"
  fi
  chk "[$p] exactly one write persists" "$(count dc)" 1

  say "[$p] each 403 reason"
  route rf github "$RUN" || return 1
  nb; local before; before="$(grep -c 'webhook-audit:' "$LOG")"
  dl /act/rf:recv "$BF"
  expect_status "[$p] no signature field" 403; has "[$p] signature-invalid" 'signature-invalid' "$RB"; has "[$p] the draft's detail" "$SIGNED_ONLY" "$RB"; has "[$p] reason missing-header" 'missing-header' "$RB"; no_www "[$p] missing"
  dl /act/rf:recv "$BF" -H 'x-hub-signature-256: sha256=zz'
  expect_status "[$p] a malformed field" 403; has "[$p] reason malformed-header" 'malformed-header' "$RB"
  dl /act/rf:recv "$BF" -H "x-hub-signature-256: $(gh_sig "$KEY" "$BF")" -H "x-hub-signature-256: $(gh_sig "$KEY" "$BF")"
  expect_status "[$p] the field sent twice" 403; has "[$p] reason malformed-header" 'malformed-header' "$RB"
  BADMAC="$(gh_sig "$KEY2" "$BF")"
  dl /act/rf:recv "$BF" -H "x-hub-signature-256: $BADMAC" -H 'x-github-event: push'
  expect_status "[$p] a signature made with another key" 403; has "[$p] signature-invalid" 'signature-invalid' "$RB"; has "[$p] does not match" 'does not match' "$RB"; no_www "[$p] mismatch"
  chk "[$p] none of the refused deliveries ran" "$(count rf)" 0
  ghdl rf:recv "$BF"; expect_status "[$p] control: the correctly signed body runs" 200

  say "[$p] a method the verb does not accept is 405 before verification"
  local meth
  for meth in GET PUT DELETE; do
    RS="$(curl -gs --max-time 30 -o "$RUN_DIR/rm.body" -D "$RUN_DIR/rm.hdr" -w '%{http_code}' -X "$meth" "$B/act/rf:recv")"
    RH="$(tr '[:upper:]' '[:lower:]' < "$RUN_DIR/rm.hdr" | tr -d '\r')"; RB="$(cat "$RUN_DIR/rm.body")"
    expect_status "[$p] $meth with no signature" 405
    has "[$p] $meth names POST in Allow" 'allow: post' "$RH"
    hasnt "[$p] $meth is not a signature refusal" 'signature-invalid' "$RB"
  done
  chk "[$p] none of the refused methods ran the verb" "$(count rf)" 1

  route sl slack "$RUN" || return 1
  nb; local now ts; now="$(date +%s)"  # wallclock-ok: a signed request timestamp the host checks against its own clock
  ts=$((now - 1000)); dl /act/sl:recv "$BF" -H "x-slack-request-timestamp: $ts" -H "x-slack-signature: $(slack_sig "$KEY" "$ts" "$BF")"
  expect_status "[$p] a stale slack timestamp" 403; has "[$p] reason stale-timestamp" 'stale-timestamp' "$RB"
  ts=$((now + 1000)); dl /act/sl:recv "$BF" -H "x-slack-request-timestamp: $ts" -H "x-slack-signature: $(slack_sig "$KEY" "$ts" "$BF")"
  expect_status "[$p] a future slack timestamp" 403; has "[$p] reason future-timestamp" 'future-timestamp' "$RB"
  dl /act/sl:recv "$BF" -H 'x-slack-request-timestamp: 12x' -H "x-slack-signature: $(slack_sig "$KEY" "$now" "$BF")"
  expect_status "[$p] a non-numeric slack timestamp" 403; has "[$p] reason malformed-header" 'malformed-header' "$RB"
  chk "[$p] none of the slack refusals ran" "$(count sl)" 0
  ts="$(date +%s)"; dl /act/sl:recv "$BF" -H "x-slack-request-timestamp: $ts" -H "x-slack-signature: $(slack_sig "$KEY" "$ts" "$BF")"  # wallclock-ok: a signed request timestamp the host checks against its own clock
  expect_status "[$p] control: a current slack timestamp runs" 200; chk "[$p] one slack write" "$(count sl)" 1

  nb; ghdl rf/child:recv "$BF"
  expect_status "[$p] a delivery reaching the verb by inheritance" 403
  has "[$p] code forbidden" '"restact_code":"forbidden"' "$RB"; has "[$p] the exact step-2 detail" "$OWN_ROUTE" "$RB"
  chk "[$p] the inherited delivery did not run" "$(count rf)" 1

  say "[$p] every step-5 failure is the same 503"
  local conds="nolisting revoked otherroute otherowner unreadable deleted" c names=
  for c in $conds; do
    route "s5$c" github "$RUN" || continue
    names="$names s5$c"
  done
  nb; ghdl s5nolisting:recv "$BF" >/dev/null
  # A mount PUT is an ordinary object write (ADR-0087 R1), where a null member removes the property.
  r="$(api PUT /act/ws/1/secrets/s5nolisting -d '{"verifiers":null}')"
  case "$(status_of "$r")" in 2??) ;; *) bad "setup: removing the listing: $r";; esac
  put_secret s5revoked "$KEY" '[]'
  put_secret s5otherroute "$KEY" "$(verifiers some/other:route alice)"
  put_secret s5otherowner "$KEY" "$(verifiers s5otherowner:recv mallory)"
  # shellcheck disable=SC2016  # `$policy` is the member's name, not a variable
  api PUT /act/ws/1/secrets/s5unreadable -d '{"$policy":{"read":["sub:nobody"],"write":["sub:alice"]}}' >/dev/null
  api DELETE /act/ws/1/secrets/s5deleted >/dev/null
  local first=
  for c in $conds; do
    nb; ghdl "s5$c:recv" "$BF"
    expect_status "[$p] step 5, $c" 503
    has "[$p] step 5, $c: unavailable" '"restact_code":"unavailable"' "$RB"
    case "$RH" in *'retry-after: 1'*) ok "[$p] step 5, $c: Retry-After: 1";; *) bad "[$p] step 5, $c: no Retry-After: 1 in: $RH";; esac
    if [ "$RS" != 503 ]; then bad "[$p] step 5, $c: byte-identity is checked on 503 answers only"; elif [ -z "$first" ]; then first="$RB"; else chk "[$p] step 5, $c: byte-identical to the first 503" "$RB" "$first"; fi
    local ran=0; [ "$c" = nolisting ] && ran=1   # its one run is the warm-up delivery made while it was still listed
    chk "[$p] step 5, $c: the verb did not run" "$(count "s5$c")" "$ran"
  done
  route s5ok github "$RUN" && { nb; ghdl s5ok:recv "$BF"; chk "[$p] control: an intact route runs" "$RS" 200; }

  say "[$p] Idempotency-Key never serves or stores a response on a verify-gated route"
  route ik github "$RUN" || return 1
  nb; dl /act/ik:recv "$BF" -H 'Idempotency-Key: k-unsigned'
  expect_status "[$p] an unsigned request with an Idempotency-Key" 403; has "[$p] signature-invalid" 'signature-invalid' "$RB"
  dl /act/ik:recv "$BF" -H 'Idempotency-Key: k-unsigned'
  expect_status "[$p] ... again: still the 403, never a stored response" 403
  ghdl_key() { dl "/act/$1" "$2" -H "x-hub-signature-256: $(gh_sig "$KEY" "$2")" -H 'x-github-event: push' -H 'Idempotency-Key: k-signed'; }
  nb; ghdl_key ik:recv "$BF"; expect_status "[$p] a signed delivery with a key" 200; has "[$p] ran" 'ran:1' "$RB"
  nb; ghdl_key ik:recv "$BF"; expect_status "[$p] a different signed body with the same key" 200
  has "[$p] ... runs (the key serves no stored response)" 'ran:2' "$RB"
  replay_hdr && bad "[$p] a different body is not a replay" || ok "[$p] ... and is no replay"

  say "[$p] key rotation through the mount takes effect at once"
  route kr github "$RUN" || return 1
  nb; ghdl kr:recv "$BF"; expect_status "[$p] a delivery signed with the first key (the key is now cached)" 200
  put_secret kr "$KEY2" "$(verifiers kr:recv alice)"
  nb; ghdl kr:recv "$BF" "$KEY2"; expect_status "[$p] a delivery signed with the rotated key verifies at once" 200
  nb; ghdl kr:recv "$BF" "$KEY"; expect_status "[$p] a delivery signed with the old key" 403
  has "[$p] ... is a mismatch" 'does not match' "$RB"
  chk "[$p] only the two good deliveries ran" "$(count kr)" 2

  say "[$p] the audit line"
  local lines; lines="$(grep -F 'webhook-audit:' "$LOG")"
  [ "$(printf '%s\n' "$lines" | grep -c .)" -gt "$before" ] && ok "[$p] the refusals wrote webhook-audit lines" || bad "[$p] no new 'webhook-audit:' lines in $LOG"
  for r in missing-header malformed-header mismatch stale-timestamp future-timestamp wrong-route not-bound replay in-flight; do
    case "$lines" in *"reason=$r"*) ok "[$p] an audit line carries reason=$r";; *) bad "[$p] no audit line with reason=$r";; esac
  done
  case "$lines" in *"scheme=github"*"reason="*|*"reason="*"scheme=github"*) ok "[$p] the line names the scheme";; *) bad "[$p] no audit line names scheme=github";; esac
  case "$lines" in *"rf:recv"*) ok "[$p] the line names the route";; *) bad "[$p] no audit line names the route rf:recv";; esac
  hasnt "[$p] no audit line carries the bad signature" "${BADMAC#sha256=}" "$(cat "$LOG")"
  hasnt "[$p] the log never carries the key" "$KEY" "$(cat "$LOG")"
  hasnt "[$p] the log never carries the rotated key" "$KEY2" "$(cat "$LOG")"
  stop_host
}

# ---- a trickled body, the lowered body cap, and the 12 MiB router limit ------------------------------------
TRICKLE="$RUN_DIR/trickle.py"
cat > "$TRICKLE" <<'PY'
import select, socket, sys, time
port, path = int(sys.argv[1]), sys.argv[2]
s = socket.create_connection(("127.0.0.1", port))
h = (f"POST {path} HTTP/1.1\r\nHost: localhost:{port}\r\nContent-Type: application/json\r\nContent-Length: 1000\r\n"
     "x-hub-signature-256: sha256=" + "0" * 64 + "\r\nx-github-event: push\r\n\r\n")
s.sendall(h.encode())
t0 = time.monotonic(); seen = b""
while time.monotonic() - t0 < 20:
    r, _, _ = select.select([s], [], [], 0.25)
    if r:
        d = s.recv(4096)
        if not d:
            print(f"CUT {time.monotonic()-t0:.1f} EOF"); sys.exit(0)
        seen += d
        print(f"CUT {time.monotonic()-t0:.1f} {seen.split(chr(13).encode())[0].decode()}"); sys.exit(0)
    try:
        s.sendall(b"x")
    except OSError:
        print(f"CUT {time.monotonic()-t0:.1f} EPIPE"); sys.exit(0)
print(f"OPEN {time.monotonic()-t0:.1f}")
PY

limit_cells() { # limit_cells <label> <iso>
  local p="$1" iso="$2" i
  # The deadline cuts the trickled bodies below, well inside the client's 20 s; it also bounds every setup write and
  # delivery here, and a store write under IO pressure can take seconds.
  start_host "$iso" RESTACT_WEBHOOK_MAX_BODY_BYTES=1024 RESTACT_REQUEST_TIMEOUT_MS=8000 RESTACT_MAX_INFLIGHT=4 RESTACT_MAX_INFLIGHT_ANONYMOUS=2 || return 1

  say "[$p] the body cap"
  route lm github "$RUN" || return 1
  head -c 1000 /dev/zero | tr '\0' 'a' > "$RUN_DIR/at-cap"
  ghdl lm:recv "$RUN_DIR/at-cap"; expect_status "[$p] control: a body under the lowered cap runs" 200
  head -c 2048 /dev/zero | tr '\0' 'b' > "$RUN_DIR/over-cap"
  ghdl lm:recv "$RUN_DIR/over-cap"
  expect_status "[$p] a body over RESTACT_WEBHOOK_MAX_BODY_BYTES" 413
  has "[$p] ... payload-too-large" 'payload-too-large' "$RB"
  chk "[$p] the oversize body did not run" "$(count lm)" 1
  case "$(grep -F 'webhook-audit:' "$LOG")" in *reason=too-large*) ok "[$p] the audit line carries reason=too-large";; *) bad "[$p] no audit line with reason=too-large";; esac

  say "[$p] a trickled body is cut with 408 and its permits return"
  local o1="$RUN_DIR/trickle.1" o2="$RUN_DIR/trickle.2"
  python3 "$TRICKLE" "$RESTACT_TEST_PORT" /act/lm:recv > "$o1" &
  local t1=$!
  python3 "$TRICKLE" "$RESTACT_TEST_PORT" /act/lm:recv > "$o2" &
  local t2=$!
  wait "$t1"; wait "$t2"
  for i in 1 2; do
    case "$(cat "$RUN_DIR/trickle.$i")" in *'HTTP/1.1 408'*) ok "[$p] trickled delivery $i is cut with 408 ($(cat "$RUN_DIR/trickle.$i"))";; *) bad "[$p] trickled delivery $i must be cut with 408, got: $(cat "$RUN_DIR/trickle.$i")";; esac
  done
  head -c 500 /dev/zero | tr '\0' 'c' > "$RUN_DIR/after"
  ghdl lm:recv "$RUN_DIR/after"; expect_status "[$p] the next delivery still runs (the permits came back)" 200
  chk "[$p] two writes in all" "$(count lm)" 2
  stop_host

  say "[$p] the router's 12 MiB limit"
  start_host "$iso" || return 1
  route big github "$RUN" || return 1
  head -c 13631488 /dev/zero | tr '\0' 'd' > "$RUN_DIR/big"
  ghdl big:recv "$RUN_DIR/big"
  expect_status "[$p] a 13 MiB delivery" 413
  chk "[$p] it did not run" "$(count big)" 0
  stop_host
}

# ---- the replay log across a restart, and across a checkpoint and restore (Fs) -----------------------------
durable_cells() { # durable_cells <label> <iso>
  local p="$1" iso="$2" snap out rc
  start_host "$iso" || return 1

  say "[$p] an accepted delivery is still a replay after a restart"
  route rs github "$RUN" || return 1
  nb; local rsbody="$BF"
  ghdl rs:recv "$rsbody"; expect_status "[$p] the delivery runs" 200
  chk "[$p] one write" "$(count rs)" 1
  restart_host "$iso" || return 1
  ghdl rs:recv "$rsbody"
  expect_status "[$p] the same delivery after the restart" 200
  replay_hdr && ok "[$p] ... is answered as a replay" || bad "[$p] a restart forgot the accepted delivery (no Restact-Webhook-Replay: 1 in: $RH)"
  chk "[$p] ... and the verb did not run again" "$(count rs)" 1

  say "[$p] a delivery accepted before a checkpoint is still a replay after a restore"
  route ck github "$RUN" || return 1
  nb; local ckbody="$BF"
  ghdl ck:recv "$ckbody"; expect_status "[$p] the delivery runs" 200
  stop_host
  out="$DATA/snapshot"
  RESTACT_DATA_DIR="$DATA/store" ./target/debug/restactd checkpoint --out "$out" >"$RUN_DIR/ckpt.out" 2>"$RUN_DIR/ckpt.err"; rc=$?
  chk "[$p] an offline checkpoint exits 0" "$rc" 0
  snap="$(cat "$RUN_DIR/ckpt.out")"
  [ -s "$out/webhook-replay.log" ] && ok "[$p] the snapshot carries webhook-replay.log" || bad "[$p] no webhook-replay.log in the snapshot $out"
  rm -f "$DATA/store/webhook-replay.log"   # the loss the restore must repair
  RESTACT_DATA_DIR="$DATA/store" ./target/debug/restactd restore --from "${snap:-$out}" >"$RUN_DIR/restore.out" 2>"$RUN_DIR/restore.err"; rc=$?
  chk "[$p] the restore exits 0" "$rc" 0
  restart_host "$iso" || return 1
  ghdl ck:recv "$ckbody"
  expect_status "[$p] the same delivery after the restore" 200
  replay_hdr && ok "[$p] ... is answered as a replay" || bad "[$p] a restore lost the accepted delivery (no Restact-Webhook-Replay: 1 in: $RH)"
  chk "[$p] ... and the verb did not run again" "$(count ck)" 1
  stop_host
}

# ---- the webhook account's default cap (ADR-0161 D20) ------------------------------------------------------
quota_cells() { # quota_cells <label> <iso>
  local p="$1" iso="$2" r line
  start_host "$iso" || return 1
  say "[$p] with no RESTACT_QUOTA_* set the boot line names the webhook account's default"
  line="$(grep -F 'quota:' "$LOG" | head -1)"
  has "[$p] the boot line has the quota posture" 'quota:' "$line"
  has "[$p] ... the default calls" 'calls=65536 (default)' "$line"
  has "[$p] ... the default fuel" 'fuel=13107200000000 (default)' "$line"
  has "[$p] ... the default window" 'window=86400s (default)' "$line"
  stop_host

  say "[$p] a receiver past a lowered cap is 429 naming the owner's webhook account; the owner's own call is admitted"
  # The setup calls are the owner's own, so they run before the cap is lowered; a restart resets the tallies.
  start_host "$iso" || return 1
  route qa github "$RUN" || return 1
  r="$(curl -gs --max-time 30 -w '\n%{http_code}' -X POST -H "Authorization: Bearer $ALICE" -H 'Content-Type: text/javascript' \
    --data-binary 'function invoke(i){ return "mine"; }' "$B/act/modules?verb=qown:fn&kind=function&lang=text/javascript")"
  chk "[$p] setup: the owner's plain verb deploys" "$(status_of "$r")" 201
  restart_host "$iso" RESTACT_QUOTA_CALLS=2 || return 1
  nb; ghdl qa:recv "$BF"; expect_status "[$p] the first delivery is admitted" 200
  nb; ghdl qa:recv "$BF"; expect_status "[$p] the second delivery is admitted" 200
  nb; ghdl qa:recv "$BF"
  expect_status "[$p] the third delivery is past the cap" 429
  has "[$p] ... naming the owner's webhook account" "the owner's webhook account" "$RB"
  r="$(api GET /act/qown:fn)"
  chk "[$p] the owner's own call is admitted (the account is not the principal's tally)" "$(status_of "$r")" 200
  chk "[$p] the refused delivery did not run" "$(count qa)" 2
  stop_host
}

# ---- boot: the switch over an in-memory store -------------------------------------------------------------
boot_cell() {
  say "Boot: the switch refuses an in-memory store"
  stop_host
  local out rc
  out="$(env -u RESTACT_DATA_DIR RESTACT_JWT_SECRET="$JWT_SECRET" RESTACT_SEED_DIRS= \
      RESTACT_SECRETS_URL="file:$RUN_DIR/mem-secrets.json" RESTACT_SECRETS_MOUNT='ws/{ws}/secrets/{name}' \
      RESTACT_WEBHOOK_VERIFICATION=on RESTACT_VERB_HTTP_HANDLERS=on timeout 30 ./target/debug/restactd 2>&1 </dev/null)"; rc=$?
  { [ "$rc" -ne 0 ] && [ "$rc" -ne 124 ]; } && ok "the boot is refused (exit $rc)" || bad "a webhook host over Mem must refuse to start, exit $rc"
  has "the refusal names the switch" 'RESTACT_WEBHOOK_VERIFICATION' "$out"
  has "the refusal names the reason" 'durable store' "$out"
}
printf '{}' > "$RUN_DIR/mem-secrets.json"; chmod 600 "$RUN_DIR/mem-secrets.json"

boot_cell
say "Backend: in-process"
main_cells inproc ''
limit_cells inproc ''
durable_cells inproc ''
quota_cells inproc ''
say "Backend: process isolation"
main_cells iso process
limit_cells iso process
durable_cells iso process
quota_cells iso process

printf '\n\033[1;34m==>\033[0m Results: \033[32m%d passed\033[0m, \033[31m%d failed\033[0m\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
