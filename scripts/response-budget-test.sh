#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Per-node byte budget for the response bytes the host holds while a client reads slowly
# (RESTACT_MAX_INFLIGHT_RESPONSE_BYTES). The budget is set to its floor (12582912 = 12288 KiB) and the blob is
# 9000000 bytes (8790 KiB), so a second one cannot be in flight. A "stalled reader" sets a 4 KiB receive buffer,
# reads only the head and stops, so the host's copy of the body stays charged. While it stalls:
#   B1 of ten stalled readers exactly one gets 200 and nine get 503 `unavailable` + Retry-After: 1; small objects
#      and /healthz are served; once they close an eleventh GET is served;
#   B3 an unsafe request (a JS action answering 6 MB) waits for room, and completes when the reader closes;
#   B4 ...and is cut with 504 `timeout` at the request deadline when the reader never closes;
#   B5 an SSE replay that does not fit is 503, and is served once the reader closes;
#   B6 `off` and `0` switch the budget off (all ten readers get 200);
#   B7 a malformed budget value refuses boot;
#   B8 a live SSE subscriber that stalls while more than the live window is published gets a `gap`, counted, before
#      the newest events, and every event is either delivered or counted (ADR-0169).
# B1b, B2 and the send-buffer halves of B6 and B7 run by default; RESPONSE_BUDGET_SENDBUF=0 skips them.
# On both executor backends (process isolation needs a data directory, so Fs only), in process on Mem and Fs (B6 and B7 once).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
FLOOR=12582912
BLOB=9000000
SMALLBLOB=2000000
TMO_MS=6000
SENDBUF="${RESPONSE_BUDGET_SENDBUF:-1}"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PASS=0; FAIL=0; HOST=; DATA=; PIDS=()
run_dir_init response-budget
LOG="$RUN_DIR/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
stop_readers() {
  local p
  for p in "${PIDS[@]:-}"; do [ -n "$p" ] && { kill "$p" 2>/dev/null; wait "$p" 2>/dev/null; }; done
  PIDS=()
}
cleanup() {
  local rc=$?
  stop_readers; stop_host; test_host_kill_port
  [ "$FAIL" -gt 0 ] && { echo "--- host log (tail) ---"; grep -niE "fail|error|panic|budget" "$LOG" | tail -40; }
  [ -n "$DATA" ] && rm -rf "$DATA"
  [ "$FAIL" -gt 0 ] && rc=1
  run_dir_finish "$rc"
}
trap cleanup EXIT

command -v python3 >/dev/null 2>&1 || { echo "FAIL: python3 is needed for the raw-socket client"; exit 1; }
[ -f "$JS_RUNNER" ] && HAVE_JS=1 || HAVE_JS=0
if [ "$HAVE_JS" = 0 ] && [ "${RESTACT_REQUIRE_JS:-0}" = 1 ]; then echo "FAIL: $JS_RUNNER missing and RESTACT_REQUIRE_JS=1"; exit 2; fi

PY="$RUN_DIR/rb.py"
cat >"$PY" <<'PYEOF'
import select, socket, sys, time

port = int(sys.argv[2])
mode = sys.argv[1]

def out(path, line):
    with open(path, "a") as f:
        f.write(line + "\n")

if mode == "stall":
    # stall PORT PATH SECS OUTFILE : a GET with a 4 KiB receive buffer; read only the head, then stop reading.
    path, secs, of = sys.argv[3], float(sys.argv[4]), sys.argv[5]
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
    s.connect(("127.0.0.1", port))
    out(of, "PEER %d" % s.getsockname()[1])
    s.sendall(f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n".encode())
    buf = b""
    s.settimeout(15)
    while b"\r\n\r\n" not in buf:
        d = s.recv(512)
        if not d:
            break
        buf += d
    text = buf.decode("latin1", "replace")
    status = text.split("\r\n", 1)[0]
    out(of, "STATUS " + status)
    for line in text.split("\r\n"):
        if line.lower().startswith("retry-after:"):
            out(of, "RETRY-AFTER " + line.split(":", 1)[1].strip())
    if " 200" in status:
        out(of, "HOLDING")
        time.sleep(secs)
    else:
        try:
            want = 0
            for line in text.split("\r\n"):
                if line.lower().startswith("content-length:"):
                    want = int(line.split(":", 1)[1])
            while len(buf.split(b"\r\n\r\n", 1)[-1]) < want:
                d = s.recv(65536)
                if not d:
                    break
                buf += d
        except OSError:
            pass
        out(of, "BODY " + buf.decode("latin1", "replace").split("\r\n\r\n", 1)[-1][:300].replace("\n", " "))

elif mode == "sub":
    # sub PORT PATH AFTER SECS : an SSE subscribe with a replay cursor; print the status and the `event: say` count.
    path, after, secs = sys.argv[3], sys.argv[4], float(sys.argv[5])
    s = socket.create_connection(("127.0.0.1", port))
    s.sendall(f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\nLast-Event-ID: {after}\r\n\r\n".encode())
    buf = b""
    t0 = time.monotonic()
    while time.monotonic() - t0 < secs:
        r, _, _ = select.select([s], [], [], 0.25)
        if r:
            try:
                d = s.recv(65536)
            except OSError:
                break
            if not d:
                break
            buf += d
    text = buf.decode("latin1", "replace")
    print("STATUS", text.split("\r\n", 1)[0])
    print("EVENTS", text.count("event: say"))

elif mode == "slow":
    # slow PORT PATH OUTFILE GOFILE : an SSE subscribe with a 4 KiB receive buffer that reads only the head, says
    # READY, stalls until GOFILE exists, then reads until the stream has been quiet for 3 s (30 s at most) and
    # summarises what arrived.
    import os, re
    path, of, gof = sys.argv[3], sys.argv[4], sys.argv[5]
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
    s.connect(("127.0.0.1", port))
    s.sendall(f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\r\n".encode())
    buf = b""
    s.settimeout(15)
    while b"\r\n\r\n" not in buf:
        d = s.recv(512)
        if not d:
            break
        buf += d
    out(of, "STATUS " + buf.decode("latin1", "replace").split("\r\n", 1)[0])
    out(of, "READY")
    t0 = time.monotonic()
    while not os.path.exists(gof) and time.monotonic() - t0 < 180:
        time.sleep(0.2)
    last = time.monotonic()
    t0 = time.monotonic()
    while time.monotonic() - last < 3 and time.monotonic() - t0 < 30:
        r, _, _ = select.select([s], [], [], 0.25)
        if r:
            try:
                d = s.recv(65536)
            except OSError:
                break
            if not d:
                break
            buf += d
            last = time.monotonic()
    text = buf.decode("latin1", "replace")
    gap = text.find("event: gap")
    mark = text.find('"mark":"LAST"')
    out(of, "SAY %d" % text.count("event: say"))
    out(of, "GAPS %d" % text.count("event: gap"))
    out(of, "MISSED %d" % len(re.findall(r'"missed"', text)))
    out(of, "LAST %d" % text.count('"mark":"LAST"'))
    out(of, "GAPFIRST %d" % (1 if gap >= 0 and mark >= 0 and gap < mark else 0))
    out(of, "DONE")

elif mode == "sock":
    # sock PORT PEER : the send buffer and send queue of the host's socket to the client port PEER, from ss.
    # Not the queue alone: net.ipv4.tcp_notsent_lowat caps it whether or not SO_SNDBUF is set.
    import os, re, subprocess
    if not os.path.exists("/proc/net/tcp"):
        print("SOCK none")
        sys.exit()
    flt = "( sport = :%d and dport = :%d )" % (port, int(sys.argv[3]))
    text = subprocess.run(["ss", "-tmnH", "state", "established", flt], capture_output=True, text=True).stdout
    buf = re.search(r"skmem:\([^)]*\btb(\d+)", text)
    if buf:
        print("SNDBUF %s TXQ %s" % (buf.group(1), text.split()[1]))
    else:
        print("SOCK missing")
PYEOF

DEPLOYED_JS=0
start_host() { # DATA_MODE(mem|fs) [KEY=VAL...]
  local mode="$1"; shift
  stop_host
  test_host_kill_port
  curl -sf "$B/healthz" >/dev/null 2>&1 && { bad "a host already answers on :$RESTACT_TEST_PORT"; return 1; }
  [ -z "$DATA" ] || rm -rf "$DATA"
  DATA=
  local dd=()
  if [ "$mode" = fs ]; then
    DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-response-budget-data.XXXXXX")"; dd=(RESTACT_DATA_DIR="$DATA")
  fi
  env RESTACT_REQUEST_TIMEOUT_MS="$TMO_MS" RESTACT_MAX_INFLIGHT_RESPONSE_BYTES="$FLOOR" RESTACT_MAX_BLOB_BYTES=9500000 \
    RESTACT_SEND_TIMEOUT_MS=120000 RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "${dd[@]}" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 300); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

py() { python3 "$PY" "$1" "$RESTACT_TEST_PORT" "${@:2}"; }
code() { curl -gs -o /dev/null -w '%{http_code}' "$@"; }
reader_sock() { py sock "$(sed -n 's/^PEER //p' "$RUN_DIR/r.1.out")" 2>&1; } # the first reader's server side

mkblob() { # PATH SIZE : PUT a blob of SIZE bytes
  head -c "$2" /dev/zero | tr '\0' 'b' >"$RUN_DIR/blob.bin"
  [ "$(code -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$RUN_DIR/blob.bin" "$B$1")" -lt 300 ] || bad "seed $1 ($2 bytes) failed"
}

# readers N PATH SECS : N stalled readers in the background; waits until each is holding its body or has read its refusal.
readers() {
  local n="$1" path="$2" secs="$3" i
  rm -f "$RUN_DIR"/r.*.out
  for i in $(seq 1 "$n"); do
    ( exec python3 "$PY" stall "$RESTACT_TEST_PORT" "$path" "$secs" "$RUN_DIR/r.$i.out" ) >/dev/null 2>&1 &
    PIDS+=("$!")
  done
  for _ in $(seq 1 150); do
    [ "$(cat "$RUN_DIR"/r.*.out 2>/dev/null | grep -c -E '^(HOLDING|BODY)')" -ge "$n" ] && return 0
    sleep 0.2
  done
  bad "only $(cat "$RUN_DIR"/r.*.out 2>/dev/null | grep -c -E '^(HOLDING|BODY)') of $n readers were holding a body or had read a refusal"
}
count_status() { cat "$RUN_DIR"/r.*.out 2>/dev/null | grep -c "^STATUS HTTP/1.1 $1"; }

# 200 within SECS for a GET of PATH (curl follows the whole body).
served_within() {
  local path="$1" secs="$2" c
  for _ in $(seq 1 $((secs * 5))); do
    c="$(code -m 20 "$B$path")"; [ "$c" = 200 ] && return 0; sleep 0.2
  done
  return 1
}

refuse_boot() { # NAME VALUE
  local name="$1" val="$2" pid rc=-1 d rl="$RUN_DIR/refuse.log"
  test_host_kill_port
  d="$(mktemp -d "${TMPDIR:-/tmp}/restact-response-budget-data.XXXXXX")"
  env "$name=$val" RESTACT_DATA_DIR="$d" ./target/debug/restactd >"$rl" 2>&1 &
  pid=$!
  test_host_wait_exit "$pid" 60 curl -sf -m 2 "$B/healthz" && rc=$TEST_HOST_EXIT
  if [ "$rc" = -1 ]; then
    test_host_kill_port
    bad "B7 $name='$val' - $(test_host_not_refused "$rl")"
  elif [ "$rc" = 0 ]; then
    bad "B7 $name='$val' - exited 0"
  elif ! grep -qF -- "$name=" "$rl"; then
    bad "B7 $name='$val' - exit $rc but no line names the variable: $(tail -3 "$rl" | cut -c1-200)"
  elif ! grep -F -- "$name=" "$rl" | grep -q 'refusing to start'; then
    bad "B7 $name='$val' - the refusal does not end 'refusing to start': $(grep -F -- "$name=" "$rl" | head -1 | cut -c1-200)"
  else
    ok "B7 $name='$val' refuses boot (exit $rc)"
  fi
  rm -rf "$d"
}

matrix() { # LABEL MODE [KEY=VAL...]
  local label="$1" mode="$2" out n; shift 2
  start_host "$mode" "$@" || return
  curl -s -o /dev/null -X PUT -H 'Content-Type: application/json' -d '{"a":"1"}' "$B/act/rb-small"
  mkblob /act/rb-blob "$BLOB"

  say "[$label] ten stalled readers of a 9 MB blob: one fits, nine are refused (floor $FLOOR)"
  readers 10 /act/rb-blob 60
  n200="$(count_status 200)"; n503="$(count_status 503)"
  [ "$n200" = 1 ] && ok "B1 exactly one reader got 200" || bad "B1 wanted one 200, got $n200 (and $n503 503s)"
  [ "$n503" = 9 ] && ok "B1 nine readers got 503" || bad "B1 wanted nine 503s, got $n503"
  cat "$RUN_DIR"/r.*.out | grep -q '^BODY .*"restact_code": *"unavailable"' && ok "B1 the refusals are restact_code unavailable" || bad "B1 no unavailable problem in the 503 bodies"
  [ "$(cat "$RUN_DIR"/r.*.out | grep -c '^RETRY-AFTER 1$')" = "$n503" ] && ok "B1 every 503 carries Retry-After: 1" || bad "B1 a 503 lacks Retry-After: 1"
  [ "$(code "$B/act/rb-small")" = 200 ] && ok "B1 a small object GET is served" || bad "B1 a small object GET was not served"
  [ "$(code "$B/healthz")" = 200 ] && ok "B1 /healthz is served" || bad "B1 /healthz was not served"
  stop_readers
  served_within /act/rb-blob 5 && ok "B1 an eleventh GET is served within 5 s of the readers closing" || bad "B1 the budget stayed charged after the readers closed"

  if [ "$HAVE_JS" = 1 ]; then
    say "[$label] an unsafe response that does not fit waits; a safe one is refused"
    local src='function invoke(i){ return "y".repeat(6000000); }'
    [ "$(code -X POST -H 'Content-Type: text/javascript' --data-binary "$src" "$B/act/modules?verb=rbx:big&kind=action&lang=text/javascript&fuel=100000000000000&wall_ms=30000")" = 201 ] \
      && ok "deploy the 6 MB action" || bad "deploy the 6 MB action"
    out="$(curl -gs -o /dev/null -m 20 -X POST -d x -w '%{http_code} %{size_download}' "$B/act/rbx:big")"
    [ "$out" = "200 6000000" ] && ok "B3 control: with room the action answers 200 and all 6 MB" || bad "B3 control wanted '200 6000000', got '$out'"

    readers 1 /act/rb-blob 120
    [ "$(count_status 200)" = 1 ] || bad "B3 the holder did not get 200"
    curl -gs -o /dev/null -m 30 -X POST -d x -w '%{http_code} %{size_download}' "$B/act/rbx:big" >"$RUN_DIR/b3.out" 2>&1 &
    local cpid=$!
    sleep 2
    if [ -s "$RUN_DIR/b3.out" ]; then bad "B3 the 6 MB POST was answered while the budget was held: $(cat "$RUN_DIR/b3.out")"; else ok "B3 no response within 2 s while the reader holds the budget"; fi
    stop_readers
    for _ in $(seq 1 100); do [ -s "$RUN_DIR/b3.out" ] && break; sleep 0.1; done
    wait "$cpid" 2>/dev/null
    [ "$(cat "$RUN_DIR/b3.out")" = "200 6000000" ] && ok "B3 once the reader closes, the POST completes with all 6 MB" || bad "B3 wanted '200 6000000', got '$(cat "$RUN_DIR/b3.out")'"

    say "[$label] a reader that never closes: the waiting POST is cut at the deadline"
    readers 1 /act/rb-blob 120
    out="$(curl -gs -m 20 -X POST -d x -w ' %{http_code} %{time_total}' "$B/act/rbx:big")"
    [[ "$out" == *' 504 '* ]] && ok "B4 the waiting POST is 504 at the request deadline" || bad "B4 wanted 504, got '${out: -40}'"
    [[ "$out" == *'"restact_code":"timeout"'* ]] && ok "B4 ...restact_code timeout" || bad "B4 the 504 is not named timeout"
    stop_readers

    say "[$label] an SSE replay that does not fit is refused"
    local pub='function invoke(i){ var d = JSON.stringify({d: "e".repeat(63 * 1024 - 20)}); for (var n = 0; n < 56; n++) publish("rbev/t", "say", d); return "ok"; }'
    [ "$(code -X POST -H 'Content-Type: text/javascript' --data-binary "$pub" "$B/act/modules?verb=rbev:pub&event=allow&kind=action&lang=text/javascript&fuel=100000000000000&wall_ms=30000")" = 201 ] || bad "deploy the publisher"
    curl -s -o /dev/null -X PUT -H 'Content-Type: application/json' -d '{"k":"v"}' "$B/act/rbev/t"
    [ "$(code -X POST -d x "$B/act/rbev:pub")" = 200 ] && ok "publish 56 events of 63 KiB" || bad "publish 56 events"
    out="$(py sub /act/rbev/t 0 3)"
    printf '%s\n' "$out" | grep -q '^STATUS HTTP/1.1 200' && printf '%s\n' "$out" | grep -q '^EVENTS 56$' && ok "B5 control: with room the replay is served, all 56 events" || bad "B5 control: $out"
    readers 1 /act/rb-blob 120
    out="$(py sub /act/rbev/t 0 3)"
    printf '%s\n' "$out" | grep -q '^STATUS HTTP/1.1 503' && ok "B5 the replay (3584 KiB) does not fit beside the held blob: 503" || bad "B5 wanted 503, got: $out"
    stop_readers
    local got=
    for _ in $(seq 1 25); do
      out="$(py sub /act/rbev/t 0 3)"
      printf '%s\n' "$out" | grep -q '^STATUS HTTP/1.1 200' && { got=1; break; }
      sleep 0.2
    done
    [ -n "$got" ] && printf '%s\n' "$out" | grep -q '^EVENTS 56$' && ok "B5 after the reader closes the replay is served, all 56 events" || bad "B5 wanted 200 and 56 events, got: $out"
  else
    echo "  (skip) [$label] B3-B5: the JS runner is not built"
  fi

  if [ "$SENDBUF" = 1 ]; then
    say "[$label] the kernel send buffer is fixed (send buffer at its default)"
    mkblob /act/rb-small-blob "$SMALLBLOB"
    readers 10 /act/rb-small-blob 60
    [ "$(count_status 200)" = 6 ] && [ "$(count_status 503)" = 4 ] && ok "B1b six 1954 KiB readers fit, four are refused" || bad "B1b wanted 6x200 and 4x503, got $(count_status 200) and $(count_status 503)"
    stop_readers
    readers 1 /act/rb-blob 60
    sleep 2
    out="$(reader_sock)"
    local _ sb txq
    read -r _ sb _ txq <<<"$out"
    if [ "$out" = "SOCK none" ]; then echo "  (skip) B2: no /proc/net/tcp on this platform"
    elif [ "$(count_status 200)" != 1 ]; then bad "B2 the stalled reader did not get 200 ($(count_status 200))"
    elif [ -z "$txq" ]; then bad "B2 no send buffer read for the stalled reader's socket: $out"
    elif [ "$txq" -lt 16384 ]; then bad "B2 the send queue never filled, so the reader did not stall: $out"
    else [ "$sb" = 131072 ] && [ "$txq" -le 131072 ] && ok "B2 the stalled reader's socket has a 131072 byte send buffer ($out)" || bad "B2 the send buffer is not the default's: $out"; fi
    stop_readers
  fi
}

# B8: the live window (ADR-0169). W is 1 MiB; a subscriber that stalls while about 8.1 MiB is published to a child
# of its topic must be told it lost events (a gap, with no count), and still receive the newest events.
live_window() { # LABEL MODE [KEY=VAL...]
  local label="$1" mode="$2" i n=43 per=3 total o="$RUN_DIR/b8.out" go="$RUN_DIR/b8.go"; shift 2
  total=$(((n + 1) * per))
  start_host "$mode" RESTACT_EVENT_TOTAL_MAX_BYTES=1048576 RESTACT_EVENT_RING_MAX_BYTES=262144 "$@" || return
  say "[$label] B8 a stalled live subscriber is told it lost events (W = 1 MiB, $total events of 63 KiB)"
  local body='var d = JSON.stringify({d: "e".repeat(63 * 1024 - 40), mark: "MARK"}); for (var n = 0; n < 3; n++) publish("rbw/t/c", "say", d); return "ok";'
  local mk
  for mk in pub last; do
    local src="function invoke(i){ ${body//MARK/${mk^^}} }"
    [ "$(code -X POST -H 'Content-Type: text/javascript' --data-binary "$src" "$B/act/modules?verb=rbw:$mk&event=allow&kind=action&lang=text/javascript&fuel=100000000000000&wall_ms=30000")" = 201 ] || bad "B8 deploy rbw:$mk"
  done
  curl -s -o /dev/null -X PUT -H 'Content-Type: application/json' -d '{"k":"v"}' "$B/act/rbw/t"
  curl -s -o /dev/null -X PUT -H 'Content-Type: application/json' -d '{"k":"v"}' "$B/act/rbw/t/c"
  rm -f "$o" "$go"
  ( exec python3 "$PY" slow "$RESTACT_TEST_PORT" "/act/rbw/t?scope=subtree" "$o" "$go" ) >/dev/null 2>&1 &
  PIDS+=("$!")
  for _ in $(seq 1 100); do grep -q '^READY' "$o" 2>/dev/null && break; sleep 0.1; done
  grep -q '^STATUS HTTP/1.1 200' "$o" 2>/dev/null && grep -q '^READY' "$o" || { bad "B8 the subscriber did not get a 200 head: $(cat "$o" 2>/dev/null)"; stop_readers; return; }
  local fails=0
  for i in $(seq 1 "$n"); do
    [ "$(code -X POST -d x "$B/act/rbw:pub")" = 200 ] || fails=$((fails+1))
  done
  [ "$(code -X POST -d x "$B/act/rbw:last")" = 200 ] || fails=$((fails+1))
  [ "$fails" = 0 ] && ok "B8 published $total events" || bad "B8 $fails of $((n+1)) publishing calls failed"
  : >"$go"
  for _ in $(seq 1 450); do grep -q '^DONE' "$o" && break; sleep 0.1; done
  local say gaps missed last first
  say="$(sed -n 's/^SAY //p' "$o")"; gaps="$(sed -n 's/^GAPS //p' "$o")"; missed="$(sed -n 's/^MISSED //p' "$o")"
  last="$(sed -n 's/^LAST //p' "$o")"; first="$(sed -n 's/^GAPFIRST //p' "$o")"
  [ "${gaps:-0}" -ge 1 ] 2>/dev/null && [ "${missed:-x}" = 0 ] && ok "B8 the subscriber got a gap frame that names no count" || bad "B8 want a gap with no count: gaps=${gaps:-?} missed-members=${missed:-?}"
  [ "${last:-0}" = "$per" ] && ok "B8 the last $per events published arrived" || bad "B8 wanted the last $per events, got ${last:-?}"
  [ "${first:-0}" = 1 ] && ok "B8 the gap precedes the newest events" || bad "B8 the gap did not precede the newest events"
  [ "${say:-$total}" -lt "$total" ] 2>/dev/null && ok "B8 the window let some events go (${say:-0} of $total delivered)" || bad "B8 every event was delivered (${say:-?} of $total): the window dropped nothing"
  stop_readers
}

say "B7 boot refusals (a malformed value is fatal, never a silent default)"
for v in "12MiB" "" "12582911" "-1"; do refuse_boot RESTACT_MAX_INFLIGHT_RESPONSE_BYTES "$v"; done
if [ "$SENDBUF" = 1 ]; then
  for v in "64KiB" "" "100" "-1"; do refuse_boot RESTACT_SEND_BUFFER_BYTES "$v"; done
fi

# Process isolation needs a data directory, so it runs on Fs only.
matrix inproc/mem mem
matrix inproc/fs fs
matrix isolation/fs fs RESTACT_ISOLATION=process

if [ "$HAVE_JS" = 1 ]; then
  live_window inproc/mem mem
  live_window inproc/fs fs
  live_window isolation/fs fs RESTACT_ISOLATION=process
else
  echo "  (skip) B8: the JS runner is not built"
fi

for v in off 0; do
  say "[inproc] RESTACT_MAX_INFLIGHT_RESPONSE_BYTES=$v switches the budget off"
  start_host mem RESTACT_MAX_INFLIGHT_RESPONSE_BYTES="$v" && {
    mkblob /act/rb-blob "$BLOB"
    readers 10 /act/rb-blob 30
    [ "$(count_status 200)" = 10 ] && ok "B6 =$v: all ten readers got 200" || bad "B6 =$v: wanted ten 200s, got $(count_status 200)"
    grep -q 'RESTACT_MAX_CONNECTIONS' "$LOG" && grep -qi 'response budget: off' "$LOG" && ok "B6 =$v: the boot log says the budget is off and warns" || bad "B6 =$v: no 'response budget: off' line and warning"
    stop_readers
  }
done
if [ "$SENDBUF" = 1 ]; then
  say "[inproc] RESTACT_SEND_BUFFER_BYTES=off leaves the kernel to autotune"
  start_host mem RESTACT_SEND_BUFFER_BYTES=off && {
    mkblob /act/rb-blob "$BLOB"
    readers 1 /act/rb-blob 30
    sleep 2
    out="$(reader_sock)"
    read -r _ sb _ <<<"$out"
    if [ "$out" = "SOCK none" ]; then echo "  (skip) B6 off: no /proc/net/tcp on this platform"
    else [ "$sb" -gt 262144 ] 2>/dev/null && ok "B6 send buffer off: the send buffer autotuned past 262144 bytes ($out)" || bad "B6 send buffer off: $out"; fi
    grep -q 'net.ipv4.tcp_wmem' "$LOG" && ok "B6 send buffer off: the boot warning names tcp_wmem" || bad "B6 send buffer off: no boot warning"
    stop_readers
  }
fi

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
