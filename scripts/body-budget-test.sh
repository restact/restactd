#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Per-node byte budget for buffered request bodies (RESTACT_MAX_INFLIGHT_BODY_BYTES), plus the boot
# refusal of a malformed RESTACT_MAX_INFLIGHT / RESTACT_REQUEST_TIMEOUT_MS / RESTACT_MAX_WASM_INFLIGHT.
#
# The budget is set to its floor (12582912) and the bodies are 9000000 bytes, so two cannot be in
# flight at once. A "holder" declares 10 MB, sends 9 MB and stalls: it keeps its bytes charged until
# the body deadline (RESTACT_REQUEST_TIMEOUT_MS) cuts it. While it stalls:
#   C1 a complete 9 MB POST is refused 503 `unavailable` with Retry-After: 1;
#   C2 a 9 MB declared body with `Expect: 100-continue` is refused before any `100 Continue`;
#   C3 bodiless requests (/healthz, an SSE subscribe, a blob GET) are served;
#   C4 once the holder is cut, the same POST is admitted (404 verb-not-deployed, not 503);
#   C5 an async operation's 9 MB input stays charged until the operation ends;
#   C6 MAX_INFLIGHT=0 and REQUEST_TIMEOUT_MS=0: still bounded, a boot warning, and a closed socket frees the bytes;
#   C7/C8 `off` and `0` switch the budget off (the second 9 MB POST is admitted);
#   C9 a malformed budget value refuses boot; C10 so does a malformed limit variable;
#   C11 a chunked body with no Content-Length is refused 503 part-way and returns its charge;
# on both executor backends (C9 and C10 once: no request is served).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
FLOOR=12582912
BODY=9000000
TMO_MS=6000
PASS=0; FAIL=0; HOST=; DATA=; HOLDER=
WORK="$(mktemp -d "${TMPDIR:-/tmp}/restact-body-budget.XXXXXX")"
LOG="$WORK/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
stop_holder() { [ -n "$HOLDER" ] && { pkill -P "$HOLDER" 2>/dev/null; kill "$HOLDER" 2>/dev/null; wait "$HOLDER" 2>/dev/null; }; HOLDER=; }
cleanup() {
  stop_holder; stop_host; test_host_kill_port
  [ "$FAIL" -gt 0 ] && { echo "--- host log (tail) ---"; grep -niE "fail|error|panic|budget" "$LOG" | tail -40; }
  rm -rf "$WORK" "${DATA:-}"
}
trap cleanup EXIT

command -v python3 >/dev/null 2>&1 || { echo "FAIL: python3 is needed for the raw-socket client"; exit 1; }

# bb.py hold|post|sse ... (raw sockets, so a body can be sent part-way and left open).
PY="$WORK/bb.py"
cat >"$PY" <<'PYEOF'
import select, socket, sys, time

def conn(port):
    return socket.create_connection(("127.0.0.1", port))

def head(method, path, port, extra):
    return (f"{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n" + extra + "\r\n").encode()

def readable(s, t):
    r, _, _ = select.select([s], [], [], t)
    return bool(r)

def recv(s):
    try:
        return s.recv(65536)
    except OSError:
        return b""

def report(buf):
    text = buf.decode("latin1", "replace")
    first = text.split("\r\n", 1)[0]
    print("STATUS", first)
    for line in text.split("\r\n"):
        if line.lower().startswith("retry-after:"):
            print("RETRY-AFTER", line.split(":", 1)[1].strip())
    if "\r\n\r\n" in text:
        print("BODY", text.split("\r\n\r\n", 1)[1][:400].replace("\n", " "))

mode = sys.argv[1]
port = int(sys.argv[2])

if mode == "hold":
    # hold PORT DECLARED SENT SECS SENTFILE : send SENT of DECLARED body bytes, then stall.
    declared, sent, secs, flag = int(sys.argv[3]), int(sys.argv[4]), float(sys.argv[5]), sys.argv[6]
    s = conn(port)
    s.sendall(head("POST", "/v1/bb-none:act", port, f"Content-Type: text/plain\r\nContent-Length: {declared}\r\n"))
    s.sendall(b"x" * sent)
    open(flag, "w").write("sent")
    t0 = time.time(); buf = b""
    while time.time() - t0 < secs:
        if readable(s, 0.25):
            d = recv(s)
            if not d:
                print(f"CLOSED {time.time()-t0:.1f}"); sys.exit(0)
            buf += d
            if b"\r\n" in buf:
                print(f"RESPONDED {time.time()-t0:.1f}"); report(buf); sys.exit(0)
    print(f"HELD {time.time()-t0:.1f}")

elif mode == "post":
    # post PORT PATH SIZE PREFIX [expect] [async] : a complete request of SIZE bytes (PREFIX then 'x').
    path, size, prefix = sys.argv[3], int(sys.argv[4]), sys.argv[5].encode()
    flags = sys.argv[6:]
    extra = f"Content-Type: text/plain\r\nContent-Length: {size}\r\n"
    if "expect" in flags: extra += "Expect: 100-continue\r\n"
    if "async" in flags: extra += "Prefer: respond-async\r\n"
    body = prefix + b"x" * (size - len(prefix))
    s = conn(port); s.sendall(head("POST", path, port, extra))
    buf = b""; cont = False
    # a refusal that needs no body arrives before any byte is sent
    if readable(s, 1.5):
        buf += recv(s)
    if buf.startswith(b"HTTP/1.1 100"):
        cont = True; buf = buf.split(b"\r\n\r\n", 1)[1] if b"\r\n\r\n" in buf else b""
    if not buf and "expect" not in flags or cont:
        off = 0
        while off < len(body) and not buf:
            try:
                off += s.send(body[off:off + 65536])
            except OSError:
                break
            if readable(s, 0):
                d = recv(s)
                if not d: break
                buf += d
    t0 = time.time()
    while b"\r\n\r\n" not in buf and time.time() - t0 < 20:
        if readable(s, 0.25):
            d = recv(s)
            if not d: break
            buf += d
    if b"\r\n\r\n" in buf and readable(s, 0.5):
        buf += recv(s)
    print("CONTINUE", "yes" if cont else "no")
    report(buf)

elif mode == "chunked":
    # chunked PORT PATH SIZE : SIZE bytes as a chunked body with no Content-Length, stopped at the first reply.
    path, size = sys.argv[3], int(sys.argv[4])
    s = conn(port)
    s.sendall(head("POST", path, port, "Content-Type: text/plain\r\nTransfer-Encoding: chunked\r\n"))
    chunk = b"x" * 65536
    buf = b""; off = 0
    while off < size and not buf:
        n = min(len(chunk), size - off)
        try:
            s.sendall(b"%x\r\n" % n + chunk[:n] + b"\r\n")
        except OSError:
            break
        off += n
        if readable(s, 0):
            buf += recv(s)
    if not buf and off >= size:
        try:
            s.sendall(b"0\r\n\r\n")
        except OSError:
            pass
    t0 = time.time()
    while b"\r\n\r\n" not in buf and time.time() - t0 < 20:
        if readable(s, 0.25):
            d = recv(s)
            if not d: break
            buf += d
    if b"\r\n\r\n" in buf and readable(s, 0.5):
        buf += recv(s)
    report(buf)

elif mode == "sse":
    # sse PORT PATH : a bodyless subscribe; print the status line and stay open one second.
    s = conn(port)
    s.sendall(head("GET", sys.argv[3], port, "Accept: text/event-stream\r\n"))
    buf = b""; t0 = time.time()
    while b"\r\n\r\n" not in buf and time.time() - t0 < 5:
        if readable(s, 0.25):
            d = recv(s)
            if not d: break
            buf += d
    print("STATUS", buf.split(b"\r\n", 1)[0].decode("latin1"))
    time.sleep(1)
    print("OPEN" if not readable(s, 0) or recv(s) != b"" else "CLOSED")
PYEOF

start_host() {
  stop_host
  test_host_kill_port
  curl -sf "$B/healthz" >/dev/null 2>&1 && { bad "a host already answers on :$RESTACT_TEST_PORT"; return 1; }
  [ -z "$DATA" ] || rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-body-budget-data.XXXXXX")"
  env RESTACT_REQUEST_TIMEOUT_MS="$TMO_MS" RESTACT_MAX_INFLIGHT_BODY_BYTES="$FLOOR" RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 300); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

py() { python3 "$PY" "$1" "$RESTACT_TEST_PORT" "${@:2}"; }
status_of() { printf '%s\n' "$1" | awk '/^STATUS/{print $3; exit}'; }
has() { printf '%s\n' "$1" | grep -qE "$2"; }

# hold_start DECLARED SENT SECS : a stalled body in the background; returns once its bytes are sent.
hold_start() {
  rm -f "$WORK/sent" "$WORK/holder.out"
  py hold "$1" "$2" "$3" "$WORK/sent" >"$WORK/holder.out" 2>&1 &
  HOLDER=$!
  for _ in $(seq 1 100); do [ -f "$WORK/sent" ] && break; sleep 0.1; done
  [ -f "$WORK/sent" ] || { bad "the holder never sent its body"; return 1; }
  sleep 1
}

# refuse_boot NAME VALUE... : the host must exit non-zero within 10 s with a line naming NAME.
refuse_boot() {
  local name="$1" val="$2" want_tail="${3:-}" pid rc=-1 d rl
  test_host_kill_port
  d="$(mktemp -d "${TMPDIR:-/tmp}/restact-body-budget-data.XXXXXX")"; rl="$WORK/refuse.log"
  env "$name=$val" RESTACT_DATA_DIR="$d" ./target/debug/restactd >"$rl" 2>&1 &
  pid=$!
  for _ in $(seq 1 100); do kill -0 "$pid" 2>/dev/null || { wait "$pid"; rc=$?; break; }; sleep 0.1; done
  if [ "$rc" = -1 ]; then
    kill "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; test_host_kill_port
    bad "$name='$val' — the host booted instead of refusing"
  elif [ "$rc" = 0 ]; then
    bad "$name='$val' — exited 0"
  elif ! grep -q "$name" "$rl"; then
    bad "$name='$val' — exit $rc but no line names the variable: $(tail -3 "$rl" | cut -c1-200)"
  elif [ -n "$want_tail" ] && ! grep -q "$want_tail" "$rl"; then
    bad "$name='$val' — the refusal does not say '$want_tail': $(grep "$name" "$rl" | head -1 | cut -c1-200)"
  else
    ok "$name='$val' refuses boot (exit $rc)"
  fi
  rm -rf "$d"
}

build_guest component demo || { echo "demo build failed"; exit 2; }
[ -f "$DEMO" ] || { echo "demo.wasm missing"; exit 2; }

matrix() {
  local label="$1"; shift
  start_host "$@" || return
  say "[$label] a stalled 9 MB body fills the budget; more body bytes are refused 503 (floor $FLOOR)"
  curl -s -o /dev/null -X PUT -H 'Content-Type: application/json' -d '{"a":"1"}' "$B/v1/bb-obj"
  curl -s -o /dev/null -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'blob-bytes' "$B/v1/bb-blob"
  hold_start 10000000 "$BODY" $((TMO_MS/1000 + 12)) || return
  out="$(py post /v1/bb-none:act "$BODY" '')"
  [ "$(status_of "$out")" = 503 ] && ok "C1 a complete 9 MB POST with the budget held is 503" || bad "C1 wanted 503, got: $out"
  has "$out" '"restact_code": *"unavailable"' && ok "C1 restact_code unavailable" || bad "C1 lacks restact_code unavailable: $out"
  has "$out" '^RETRY-AFTER 1$' && ok "C1 Retry-After: 1" || bad "C1 lacks Retry-After: 1: $out"

  out="$(py post /v1/bb-none:act "$BODY" '' expect)"
  [ "$(status_of "$out")" = 503 ] && ok "C2 Expect: 100-continue is refused 503" || bad "C2 wanted 503, got: $out"
  has "$out" '^CONTINUE no$' && ok "C2 no 100 Continue was sent (the upload never started)" || bad "C2 the host invited the body: $out"

  say "[$label] a chunked body with no Content-Length is refused part-way"
  out="$(py chunked /v1/bb-none:act "$BODY")"
  [ "$(status_of "$out")" = 503 ] && ok "C11 a chunked 9 MB POST is refused 503 part-way" || bad "C11 wanted 503, got: $out"
  has "$out" '"restact_code": *"unavailable"' && has "$out" '^RETRY-AFTER 1$' && ok "C11 unavailable with Retry-After: 1" || bad "C11 lacks unavailable or Retry-After: $out"
  # 3 MB fits in the 3.58 MB left only once the chunked request has returned what it charged
  out="$(py post /v1/bb-none:act 3000000 '')"
  [ "$(status_of "$out")" = 404 ] && ok "C11 the refused request returned its charge: a 3 MB POST is admitted (404)" || bad "C11 wanted 404, got: $out"

  [ -z "$(curl -s -o /dev/null -w '%{http_code}' "$B/healthz" | grep -v 200)" ] && ok "C3 /healthz is served" || bad "C3 /healthz not served"
  out="$(py sse /v1/bb-obj)"
  has "$out" '^STATUS HTTP/1.1 200' && has "$out" '^OPEN$' && ok "C3 a bodiless SSE subscribe is served and stays open" || bad "C3 SSE subscribe: $out"
  [ "$(curl -s "$B/v1/bb-blob")" = "blob-bytes" ] && ok "C3 a blob GET returns its bytes" || bad "C3 blob GET"

  say "[$label] once the holder is cut the budget is free again"
  wait "$HOLDER" 2>/dev/null; HOLDER=
  has "$(cat "$WORK/holder.out")" '^STATUS HTTP/1.1 408' && ok "the stalled holder was cut with 408" || bad "the holder was not cut with 408: $(cat "$WORK/holder.out")"
  out="$(py post /v1/bb-none:act "$BODY" '')"
  [ "$(status_of "$out")" = 404 ] && ok "C4 the same POST is admitted (404 verb-not-deployed)" || bad "C4 wanted 404, got: $out"

  say "[$label] an async operation's input stays charged until it ends"
  dc="$(curl -gs -o /dev/null -w '%{http_code}' -X POST --data-binary @"$DEMO" "$B/v1/modules?verb=bb:spin&kind=action&fuel=100000000000000&wall_ms=5000")"
  [ "$dc" = 201 ] && ok "deploy the spinner (HTTP $dc)" || bad "deploy the spinner — wanted 201, got $dc"
  out="$(py post /v1/bb:spin "$BODY" 'loop ' async)"
  [ "$(status_of "$out")" = 202 ] && ok "C5 respond-async answers 202" || bad "C5 wanted 202, got: $out"
  opid="$(printf '%s\n' "$out" | sed -n 's/.*"name": *"operations\/\([^"]*\)".*/\1/p' | head -1)"
  [ -n "$opid" ] || bad "C5 no operation id in: $out"
  out="$(py post /v1/bb-none:act "$BODY" '')"
  [ "$(status_of "$out")" = 503 ] && ok "C5 a 9 MB POST while the operation holds its input is 503" || bad "C5 wanted 503, got: $out"
  done_=
  for _ in $(seq 1 200); do
    curl -s "$B/operations/$opid" | grep -qE '"done": *true' && { done_=1; break; }
    sleep 0.2
  done
  [ -n "$done_" ] && ok "C5 the operation finished" || bad "C5 the operation never finished"
  out="$(py post /v1/bb-none:act "$BODY" '')"
  [ "$(status_of "$out")" = 404 ] && ok "C5 the input's charge is returned: the POST is admitted (404)" || bad "C5 wanted 404 after the operation, got: $out"
}

say "boot refusals (a malformed value is fatal, never a silent default)"
for v in "12MiB" "" "12582911" "-1"; do refuse_boot RESTACT_MAX_INFLIGHT_BODY_BYTES "$v" "refusing to start"; done
# C10: a malformed limit variable refuses boot.
for n in RESTACT_MAX_INFLIGHT RESTACT_REQUEST_TIMEOUT_MS RESTACT_MAX_WASM_INFLIGHT; do
  for v in abc 12x -1 ""; do refuse_boot "$n" "$v"; done
done
# a count above tokio's permit ceiling is a refusal naming the variable, not a panic
for n in RESTACT_MAX_INFLIGHT RESTACT_MAX_WASM_INFLIGHT; do refuse_boot "$n" 9223372036854775807 "refusing to start"; done

matrix inproc
matrix isolation RESTACT_ISOLATION=process

say "[inproc] RESTACT_MAX_INFLIGHT=0 RESTACT_REQUEST_TIMEOUT_MS=0: the budget still bounds the bytes"
start_host RESTACT_MAX_INFLIGHT=0 RESTACT_REQUEST_TIMEOUT_MS=0 && {
  grep -E 'RESTACT_MAX_INFLIGHT_BODY_BYTES' "$LOG" | grep -q 'RESTACT_REQUEST_TIMEOUT_MS' && ok "C6 the boot log warns about a body deadline of 0" || bad "C6 no boot warning naming both variables"
  hold_start 10000000 "$BODY" 60 && {
    out="$(py post /v1/bb-none:act "$BODY" '')"
    [ "$(status_of "$out")" = 503 ] && ok "C6 a 9 MB POST is 503 with no request cap and no deadline" || bad "C6 wanted 503, got: $out"
    stop_holder
    got=
    for _ in $(seq 1 25); do
      out="$(py post /v1/bb-none:act "$BODY" '')"
      [ "$(status_of "$out")" = 404 ] && { got=1; break; }
      sleep 0.2
    done
    [ -n "$got" ] && ok "C6 a closed socket returns its bytes: the POST is admitted (404)" || bad "C6 the budget stayed charged after the holder disconnected: $out"
  }
}

for v in off 0; do
  say "[inproc] RESTACT_MAX_INFLIGHT_BODY_BYTES=$v switches the budget off"
  start_host RESTACT_MAX_INFLIGHT_BODY_BYTES="$v" && {
    [ "$v" = off ] && { grep -qi 'request-body budget: off' "$LOG" && ok "C7 the boot log says the budget is off" || bad "C7 no 'request-body budget: off' line"; }
    hold_start 10000000 "$BODY" 20 && {
      out="$(py post /v1/bb-none:act "$BODY" '')"
      [ "$(status_of "$out")" = 404 ] && ok "C7/C8 =$v: a 9 MB POST beside a stalled 9 MB body is admitted (404)" || bad "C7/C8 =$v wanted 404, got: $out"
      stop_holder
    }
  }
done

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
