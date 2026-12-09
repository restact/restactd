#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# The blocking-read limiter (ADR-0175): RESTACT_MAX_BLOCKING_READS and RESTACT_MAX_BLOCKING_READS_ANONYMOUS.
# A covered read (listing, ?meta, discovery, /openapi.json, :verb property reads, event subscribes, a webhook delivery's
# pre-signature reads, the facet's list tools) takes a
# read permit before it hops to the blocking pool and the blocking task keeps it until the read ends, so a request
# that disconnects does not free capacity for the next one. A debug-build hook, RESTACT_TEST_READ_PAUSE_DIR, parks a
# read inside the permit: it parks once <dir>/arm exists, writes <dir>/reached, and waits for <dir>/release.
#
#   B1 boot lines (open host, HS256 host, `off` with its warning, the blocking-pool warning);
#   B2 malformed values of either variable refuse boot, naming the variable;
#   B3 a parked listing fills a limit of 1: a further listing, discovery and /openapi.json answer 503 + Retry-After: 1,
#      and a data-plane PUT still completes;
#   B4 a killed client does not return the permit: a new listing is still 503 until the read ends, then 200;
#   B5 under HS256 the anonymous share is full at once (429 quota, no wait) while an authenticated listing is admitted;
#   B6 `off`: two parked listings, neither refused.
# B3-B6 run once in-process and once under RESTACT_ISOLATION=process.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
command -v openssl >/dev/null 2>&1 || { echo "skip: needs openssl to mint JWTs"; exit 0; }
PASS=0; FAIL=0; HOST=; DATA=; BG=(); LAST_BG=; run_dir_init read-limit; LOG="$RUN_DIR/host.log"
PAUSE="$RUN_DIR/pause"
SECRET="read-limit-test-secret-$$-padding-to-32-bytes"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$1\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}
# body_note [FILE] : the problem body's restact_code and detail for a failure message (default: the last get's body);
# the first 200 bytes verbatim when it is not JSON.
body_note() {
  python3 -I -c 'import json,sys
b = open(sys.argv[1], "rb").read()
try:
    d = json.loads(b)
    print("restact_code=%s detail=%s" % (d["restact_code"], d["detail"])[:200])
except Exception:
    print(b[:200].decode("utf-8", "replace"))' "${1:-$RUN_DIR/get.body}" 2>/dev/null
}

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
stop_bg() { local p; for p in "${BG[@]:-}"; do [ -n "$p" ] && { kill "$p" 2>/dev/null; wait "$p" 2>/dev/null; }; done; BG=(); }
cleanup() {
  local rc=$?
  stop_bg; stop_host; test_host_kill_port
  [ "$FAIL" -gt 0 ] && { echo "--- host log (tail) ---"; grep -niE "fail|error|panic|blocking reads" "$LOG" | tail -40; }
  [ -n "$DATA" ] && rm -rf "${DATA:?}"
  [ "$FAIL" -gt 0 ] && [ "$rc" -eq 0 ] && rc=1
  run_dir_finish "$rc"
}
trap cleanup EXIT

# start_host [ENV=VAL...] : a host on the suite's port; the pause directory is empty (unarmed).
start_host() {
  stop_bg; stop_host
  test_host_kill_port
  curl -sf "$B/healthz" >/dev/null 2>&1 && { bad "a host already answers on :$RESTACT_TEST_PORT"; return 1; }
  [ -z "$DATA" ] || rm -rf "${DATA:?}"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-read-limit-data.XXXXXX")"
  rm -rf "${PAUSE:?}"; mkdir -p "$PAUSE"
  env RESTACT_DATA_DIR="$DATA" RESTACT_TEST_READ_PAUSE_DIR="$PAUSE" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 300); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# bg_get NAME PATH [AUTH-TOKEN] : a request in the background; NAME.code lands in the run directory.
bg_get() {
  local name="$1" path="$2" tok="${3:-}" auth=()
  [ -n "$tok" ] && auth=(-H "Authorization: Bearer $tok")
  : >"${RUN_DIR:?}/${name:?}.code"
  ( curl -s --max-time 60 -o /dev/null -w '%{http_code}' "${auth[@]}" "$B$path" >"${RUN_DIR:?}/${name:?}.code" 2>/dev/null ) &
  LAST_BG=$!
  BG+=("$LAST_BG")
}
code_of() { cat "$RUN_DIR/$1.code" 2>/dev/null; }
wait_code() { # wait_code NAME SECS : the request's status once it has answered, else empty
  local i
  for i in $(seq 1 $(( $2 * 10 ))); do [ -s "$RUN_DIR/$1.code" ] && { code_of "$1"; return; }; sleep 0.1; done
}
# get PATH [TOKEN] : status, Retry-After and elapsed milliseconds, space separated.
get() {
  local path="$1" tok="${2:-}" auth=() out
  [ -n "$tok" ] && auth=(-H "Authorization: Bearer $tok")
  # curl's own time_total is monotonic; a wall-clock step must not change the measured wait.
  out="$(curl -s --max-time 20 -o "$RUN_DIR/get.body" -D "$RUN_DIR/get.hdr" -w '%{http_code} %{time_total}' "${auth[@]}" "$B$path")"
  printf '%s %s %s' "${out%% *}" "$(tr -d '\r' <"$RUN_DIR/get.hdr" | awk 'tolower($1)=="retry-after:"{print $2}')" "$(awk -v t="${out#* }" 'BEGIN{printf "%d", t*1000}')"
}
f1() { printf '%s' "$1" | awk '{print $1}'; }
f2() { printf '%s' "$1" | awk '{print $2}'; }
f3() { printf '%s' "$1" | awk '{print $3}'; }
arm() { touch "$PAUSE/arm"; }
release() { touch "$PAUSE/release"; }
reached() { local i; for i in $(seq 1 100); do [ -e "$PAUSE/reached" ] && return 0; sleep 0.1; done; return 1; }
boot_line() { grep -F -- "$1" "$LOG" >/dev/null 2>&1; }

# refuse_boot NAME VALUE [ENV=VAL...] : the host must exit non-zero (within 60 s, never serving), naming NAME and `refusing to start`.
refuse_boot() {
  local name="$1" val="$2" pid rc=-1 d rl; shift 2
  test_host_kill_port
  d="$(mktemp -d "${TMPDIR:-/tmp}/restact-read-limit-data.XXXXXX")"; rl="$RUN_DIR/refuse.log"
  env "$name=$val" "$@" RESTACT_DATA_DIR="$d" ./target/debug/restactd >"$rl" 2>&1 &
  pid=$!
  test_host_wait_exit "$pid" 60 curl -sf -m 2 "$B/healthz" && rc=$TEST_HOST_EXIT
  if [ "$rc" = -1 ]; then
    test_host_kill_port
    bad "B2 $name='$val' — $(test_host_not_refused "$rl")"
  elif [ "$rc" = 0 ]; then
    bad "B2 $name='$val' — exited 0"
  elif ! grep -q "$name='" "$rl" || ! grep -q 'refusing to start' "$rl"; then
    bad "B2 $name='$val' — exit $rc but no line names the variable with 'refusing to start': $(tail -3 "$rl" | cut -c1-200)"
  else
    ok "B2 $name='$val' refuses boot (exit $rc)"
  fi
  rm -rf "${d:?}"
}

say "B0 the failure-message helper reads a problem body"
printf '%s' '{"detail":"read slots full","restact_code":"unavailable","restact_verb":"","status":503,"title":"t","type":"about:blank"}' >"$RUN_DIR/note.body"
n="$(body_note "$RUN_DIR/note.body")"
case "$n" in *unavailable*"read slots full"*) ok "B0 body_note prints the code and the detail";; *) bad "B0 body_note printed: $n";; esac

say "B1 boot lines"
start_host && {
  boot_line 'blocking reads: 64; anonymous share: inactive (no authentication configured)' && ok "B1 an open host: limit 64, share inactive" || bad "B1 open host line missing: $(grep -i 'blocking reads' "$LOG" | head -2)"
  ! boot_line 'reaches the 512-thread blocking pool' && ok "B1 no pool warning at the defaults" || bad "B1 pool warning at the defaults"
}
start_host RESTACT_JWT_SECRET="$SECRET" && {
  boot_line 'blocking reads: 64; anonymous share: 32 of 64' && ok "B1 HS256: share 32 of 64" || bad "B1 HS256 line missing: $(grep -i 'blocking reads' "$LOG" | head -2)"
}
start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_MAX_BLOCKING_READS_ANONYMOUS=off && {
  boot_line 'blocking reads: 64; anonymous share: off' && ok "B1 share off" || bad "B1 share-off line missing: $(grep -i 'blocking reads' "$LOG" | head -2)"
}
start_host RESTACT_MAX_BLOCKING_READS=off && {
  boot_line 'blocking reads: off' && ok "B1 limit off line" || bad "B1 off line missing: $(grep -i 'blocking reads' "$LOG" | head -2)"
  boot_line 'warning: RESTACT_MAX_BLOCKING_READS is off; store reads for listings, metadata, discovery and the OpenAPI document are bounded only by the 512-thread blocking pool' && ok "B1 off warning" || bad "B1 off warning missing"
}
start_host RESTACT_MAX_WASM_INFLIGHT=480 && {
  boot_line 'warning: RESTACT_MAX_WASM_INFLIGHT plus RESTACT_MAX_BLOCKING_READS reaches the 512-thread blocking pool; other blocking work can queue behind them' && ok "B1 pool warning at 480 + 64" || bad "B1 pool warning missing"
}
stop_host

say "B2 boot refusals"
for v in OFF -1 64k ""; do refuse_boot RESTACT_MAX_BLOCKING_READS "$v"; done
for v in OFF -1 64k ""; do refuse_boot RESTACT_MAX_BLOCKING_READS_ANONYMOUS "$v"; done
refuse_boot RESTACT_MAX_BLOCKING_READS_ANONYMOUS 64k RESTACT_MAX_BLOCKING_READS=off

# matrix LABEL [ENV=VAL...] : B3 and B4 on an open host with one read permit.
matrix() {
  local label="$1" g got; shift
  say "[$label] B3 a parked listing fills a limit of 1"
  start_host RESTACT_MAX_BLOCKING_READS=1 "$@" || return
  arm
  bg_get parked /v1
  reached && ok "B3 the first listing parked inside its permit" || { bad "B3 the listing never reached the pause (is RESTACT_TEST_READ_PAUSE_DIR wired?)"; return; }
  g="$(get /v1)"
  { [ "$(f1 "$g")" = 503 ] && [ "$(f2 "$g")" = 1 ] && [ "$(f3 "$g")" -ge 800 ]; } && ok "B3 a further listing waits, then 503 + Retry-After: 1 ($(f3 "$g") ms)" || bad "B3 listing wanted 503/1/>=800ms, got: $g $(body_note)"
  g="$(get /.well-known/restact)"; [ "$(f1 "$g")" = 503 ] && [ "$(f2 "$g")" = 1 ] && ok "B3 discovery 503 + Retry-After: 1" || bad "B3 discovery wanted 503/1, got: $g $(body_note)"
  g="$(get /openapi.json)"; [ "$(f1 "$g")" = 503 ] && [ "$(f2 "$g")" = 1 ] && ok "B3 /openapi.json 503 + Retry-After: 1" || bad "B3 openapi wanted 503/1, got: $g $(body_note)"
  g="$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H 'Content-Type: application/json' -d '{"a":"1"}' "$B/v1/rl-obj")"
  case "$g" in 2??) ok "B3 a data-plane PUT completes meanwhile ($g)";; *) bad "B3 PUT wanted 2xx, got $g";; esac
  g="$(curl -s -o /dev/null -w '%{http_code}' "$B/v1/rl-obj")"; [ "$g" = 200 ] && ok "B3 a data-plane GET is not held up" || bad "B3 GET /v1/rl-obj wanted 200, got $g"
  [ "$(curl -s -o /dev/null -w '%{http_code}' "$B/readyz")" = 200 ] && ok "B3 /readyz answers" || bad "B3 /readyz did not answer 200"

  say "[$label] B4 a killed client does not return the permit"
  # curl is the subshell's child: kill it first, since once the subshell is gone `pkill -P` finds nothing and curl lives on.
  pkill -P "$LAST_BG" 2>/dev/null; kill "$LAST_BG" 2>/dev/null; sleep 0.5
  pgrep -f "curl .*$B/v1\$" >/dev/null && bad "B4 the dropped client's curl is still running" || ok "B4 the client is really gone"
  g="$(get /v1)"; [ "$(f1 "$g")" = 503 ] && ok "B4 after the client is gone the permit is still held (503)" || bad "B4 wanted 503 after the kill, got: $g"
  release
  got=
  for _ in $(seq 1 100); do g="$(get /v1)"; [ "$(f1 "$g")" = 200 ] && { got=1; break; }; sleep 0.2; done
  [ -n "$got" ] && ok "B4 once the read ends the next listing answers 200" || bad "B4 the permit never came back: $g"
}

# anon_matrix LABEL [ENV=VAL...] : B5, HS256 with 4 permits and a share of 1.
anon_matrix() {
  local label="$1" g tok; shift
  tok="$(mint alice)"
  say "[$label] B5 the anonymous share"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_MAX_BLOCKING_READS=4 RESTACT_MAX_BLOCKING_READS_ANONYMOUS=1 "$@" || return
  arm
  bg_get anon1 /v1
  reached && ok "B5 an anonymous listing parked" || { bad "B5 the anonymous listing never reached the pause (is RESTACT_TEST_READ_PAUSE_DIR wired?)"; return; }
  g="$(get /v1)"
  { [ "$(f1 "$g")" = 429 ] && [ "$(f2 "$g")" = 1 ] && [ "$(f3 "$g")" -lt 700 ]; } && ok "B5 a second anonymous listing is 429 + Retry-After: 1 at once ($(f3 "$g") ms)" || bad "B5 wanted 429/1/<700ms, got: $g"
  bg_get auth1 /v1 "$tok"
  sleep 1
  [ -z "$(code_of auth1)" ] && ok "B5 an authenticated listing is admitted (it parks, it is not refused)" || bad "B5 the authenticated listing was answered while parked: $(code_of auth1)"
  release
  [ "$(wait_code auth1 20)" = 200 ] && ok "B5 the authenticated listing answers 200 after release" || bad "B5 authenticated listing wanted 200, got '$(code_of auth1)'"
  [ "$(wait_code anon1 20)" = 200 ] && ok "B5 the parked anonymous listing answers 200" || bad "B5 anonymous listing wanted 200, got '$(code_of anon1)'"
}

# off_matrix LABEL [ENV=VAL...] : B6, no limit.
off_matrix() {
  local label="$1"; shift
  say "[$label] B6 off: nothing is refused"
  start_host RESTACT_MAX_BLOCKING_READS=off "$@" || return
  arm
  bg_get p1 /v1; bg_get p2 /v1
  reached || { bad "B6 the listings never reached the pause (is RESTACT_TEST_READ_PAUSE_DIR wired?)"; return; }
  sleep 2
  [ -z "$(code_of p1)$(code_of p2)" ] && ok "B6 two listings both park, neither answered 503 within 2 s" || bad "B6 a listing was answered while parked: p1='$(code_of p1)' p2='$(code_of p2)'"
  release
  { [ "$(wait_code p1 20)" = 200 ] && [ "$(wait_code p2 20)" = 200 ]; } && ok "B6 both answer 200 after release" || bad "B6 wanted 200/200, got '$(code_of p1)' '$(code_of p2)'"
}

matrix inproc
matrix isolation RESTACT_ISOLATION=process
anon_matrix inproc
anon_matrix isolation RESTACT_ISOLATION=process
off_matrix inproc
off_matrix isolation RESTACT_ISOLATION=process

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
