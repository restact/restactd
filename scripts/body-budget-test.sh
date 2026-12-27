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
#
# The anonymous shares (ADR-0170), with RESTACT_JWT_SECRET set and a budget of twice the floor:
#   S1 a stalled anonymous 9 MB body keeps a second anonymous one out (429 quota, before any byte under Expect), and an
#      authenticated 9 MB POST is still admitted;
#   S2 a junk bearer is classed anonymous, so it gets the same 429;
#   S3 an open host has no shares (boot line `anonymous shares: inactive`; two anonymous holders both hold);
#   S4 RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS=off: both hold (control);
#   S5 with RESTACT_MAX_INFLIGHT=4 two anonymous requests hold slots, the next two get 429 at once, and an authenticated
#      POST and /healthz are answered at once;
#   S6 RESTACT_MAX_INFLIGHT_ANONYMOUS=off: all four hold (control);
#   S7 a malformed share variable refuses boot (once);
#   M1 with RESTACT_MCP=1, a small /mcp request is served; a tools/call whose arguments are 20000 small objects is charged past the
#      budget and is 413 (no Retry-After) for any caller, with a body-incomplete access-log line for a verified one; a charge that fits an idle node
#      is served, then refused beside a stalled body (429 quota against the share, 503 unavailable against the node, Retry-After: 1) and
#      served again once the stalled body is cut; a tools/call with one long string value is served;
#   S8 RESTACT_ACCESS_LOG=1: a refused or cut authenticated body logs `body-incomplete` with its subject and the path
#      without its query; a completed body and an anonymous drop log none.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
FLOOR=12582912
BODY=9000000
# Wide enough that an admitted 9 MB POST, which a process-isolation worker must decode, finishes well inside it on a loaded box.
TMO_MS=12000
SECRET="body-budget-secret-$$-padding-to-32-bytes"
PASS=0; FAIL=0; HOST=; DATA=; HOLDER=; HP=()
WORK="$(mktemp -d "${TMPDIR:-/tmp}/restact-body-budget.XXXXXX")"
LOG="$WORK/host.log"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
stop_holder() { [ -n "$HOLDER" ] && { pkill -P "$HOLDER" 2>/dev/null; kill "$HOLDER" 2>/dev/null; wait "$HOLDER" 2>/dev/null; }; HOLDER=; }
stop_holders() { local p; for p in "${HP[@]}"; do pkill -P "$p" 2>/dev/null; kill "$p" 2>/dev/null; wait "$p" 2>/dev/null; done; HP=(); }
cleanup() {
  stop_holders; stop_holder; stop_host; test_host_kill_port
  [ "$FAIL" -gt 0 ] && { echo "--- host log (tail) ---"; grep -niE "fail|error|panic|budget" "$LOG" | tail -40; }
  rm -rf "$WORK" "${DATA:-}"
}
trap cleanup EXIT

command -v openssl >/dev/null 2>&1 || { echo "FAIL: openssl is needed to mint JWTs"; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "FAIL: python3 is needed for the raw-socket client"; exit 1; }

# bb.py hold|post|sse ... (raw sockets, so a body can be sent part-way and left open).
PY="$WORK/bb.py"
cat >"$PY" <<'PYEOF'
import os, select, socket, sys, time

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

def options(args):
    # path=P, hdr=Name: value (repeatable), close=FILE (hold only)
    o = {"path": "/act/bb-none:act", "hdr": "", "close": None}
    for a in args:
        if a.startswith("path="): o["path"] = a[5:]
        elif a.startswith("hdr="): o["hdr"] += a[4:] + "\r\n"
        elif a.startswith("close="): o["close"] = a[6:]
    return o

if mode == "hold":
    # hold PORT DECLARED SENT SECS SENTFILE [path=P] [hdr=H]... [close=FILE]
    # Send SENT of DECLARED body bytes, then stall; close the socket when FILE appears.
    declared, sent, secs, flag = int(sys.argv[3]), int(sys.argv[4]), float(sys.argv[5]), sys.argv[6]
    o = options(sys.argv[7:])
    s = conn(port)
    try:
        s.sendall(head("POST", o["path"], port, f"Content-Type: text/plain\r\nContent-Length: {declared}\r\n" + o["hdr"]))
        s.sendall(b"x" * sent)
    except OSError:
        pass  # refused before the upload finished; the reply is read below
    open(flag, "w").write("sent")
    t0 = time.monotonic(); buf = b""
    while time.monotonic() - t0 < secs:
        if o["close"] and os.path.exists(o["close"]):
            s.close(); print(f"CLOSED-BY-US {time.monotonic()-t0:.1f}"); sys.exit(0)
        if readable(s, 0.25):
            d = recv(s)
            if not d:
                print(f"CLOSED {time.monotonic()-t0:.1f}"); sys.exit(0)
            buf += d
            if b"\r\n" in buf:
                print(f"RESPONDED {time.monotonic()-t0:.1f}"); report(buf); sys.exit(0)
    print(f"HELD {time.monotonic()-t0:.1f}")

elif mode == "post":
    # post PORT PATH SIZE PREFIX [expect] [early] [async] : (early: wait for a refusal before sending the body) a complete request of SIZE bytes (PREFIX then 'x').
    path, size, prefix = sys.argv[3], int(sys.argv[4]), sys.argv[5].encode()
    flags = sys.argv[6:]
    extra = f"Content-Type: text/plain\r\nContent-Length: {size}\r\n" + options(flags)["hdr"]
    if "expect" in flags: extra += "Expect: 100-continue\r\n"
    if "async" in flags: extra += "Prefer: respond-async\r\n"
    body = prefix + b"x" * (size - len(prefix))
    s = conn(port); s.sendall(head("POST", path, port, extra))
    buf = b""; cont = False
    # a refusal that needs no body arrives before any byte is sent; only a cell expecting one waits for it
    if ("expect" in flags or "early" in flags) and readable(s, 1.5):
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
    t0 = time.monotonic()
    while b"\r\n\r\n" not in buf and time.monotonic() - t0 < 20:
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
    t0 = time.monotonic()
    while b"\r\n\r\n" not in buf and time.monotonic() - t0 < 20:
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
    buf = b""; t0 = time.monotonic()
    while b"\r\n\r\n" not in buf and time.monotonic() - t0 < 5:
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


b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$1\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}

# hold_n IDX DECLARED SENT SECS [bb.py hold options] : one more stalled body in the background; returns once sent.
hold_n() {
  local i="$1"; shift
  rm -f "$WORK/sent$i" "$WORK/h$i.out"
  py hold "$1" "$2" "$3" "$WORK/sent$i" "${@:4}" >"$WORK/h$i.out" 2>&1 &
  HP[i]=$!
  for _ in $(seq 1 100); do [ -f "$WORK/sent$i" ] && break; sleep 0.1; done
  [ -f "$WORK/sent$i" ] || { bad "holder $i never sent its body"; return 1; }
}
# anon_host [ENV=VAL...] : an authenticated host (or, with RESTACT_JWT_SECRET= given empty, an open one) at twice the floor.
anon_host() {
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_MAX_INFLIGHT_BODY_BYTES=$((FLOOR*2)) "$@"
}
AUTH() { printf 'hdr=Authorization: Bearer %s' "$1"; }

# refuse_boot NAME VALUE... : the host must exit non-zero (within 60 s, never serving) with a line naming NAME.
refuse_boot() {
  local name="$1" val="$2" want_tail="${3:-}" pid rc=-1 d rl
  test_host_kill_port
  d="$(mktemp -d "${TMPDIR:-/tmp}/restact-body-budget-data.XXXXXX")"; rl="$WORK/refuse.log"
  env "$name=$val" RESTACT_DATA_DIR="$d" ./target/debug/restactd >"$rl" 2>&1 &
  pid=$!
  test_host_wait_exit "$pid" 60 curl -sf -m 2 "$B/healthz" && rc=$TEST_HOST_EXIT
  if [ "$rc" = -1 ]; then
    test_host_kill_port
    bad "$name='$val' — $(test_host_not_refused "$rl")"
  elif [ "$rc" = 0 ]; then
    bad "$name='$val' — exited 0"
  elif ! grep -qF -- "$name=" "$rl"; then
    bad "$name='$val' — exit $rc but no line names the variable: $(tail -3 "$rl" | cut -c1-200)"
  elif [ -n "$want_tail" ] && ! grep -F -- "$name=" "$rl" | grep -q "$want_tail"; then
    bad "$name='$val' — the refusal does not say '$want_tail': $(grep -F -- "$name=" "$rl" | head -1 | cut -c1-200)"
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
  curl -s -o /dev/null -X PUT -H 'Content-Type: application/json' -d '{"a":"1"}' "$B/act/bb-obj"
  curl -s -o /dev/null -X PUT -H 'Content-Type: application/octet-stream' --data-binary 'blob-bytes' "$B/act/bb-blob"
  hold_start 10000000 "$BODY" $((TMO_MS/1000 + 12)) || return
  out="$(py post /act/bb-none:act "$BODY" '' early)"
  [ "$(status_of "$out")" = 503 ] && ok "C1 a complete 9 MB POST with the budget held is 503" || bad "C1 wanted 503, got: $out"
  has "$out" '"restact_code": *"unavailable"' && ok "C1 restact_code unavailable" || bad "C1 lacks restact_code unavailable: $out"
  has "$out" '^RETRY-AFTER 1$' && ok "C1 Retry-After: 1" || bad "C1 lacks Retry-After: 1: $out"

  out="$(py post /act/bb-none:act "$BODY" '' expect)"
  [ "$(status_of "$out")" = 503 ] && ok "C2 Expect: 100-continue is refused 503" || bad "C2 wanted 503, got: $out"
  has "$out" '^CONTINUE no$' && ok "C2 no 100 Continue was sent (the upload never started)" || bad "C2 the host invited the body: $out"

  say "[$label] a chunked body with no Content-Length is refused part-way"
  out="$(py chunked /act/bb-none:act "$BODY")"
  [ "$(status_of "$out")" = 503 ] && ok "C11 a chunked 9 MB POST is refused 503 part-way" || bad "C11 wanted 503, got: $out"
  has "$out" '"restact_code": *"unavailable"' && has "$out" '^RETRY-AFTER 1$' && ok "C11 unavailable with Retry-After: 1" || bad "C11 lacks unavailable or Retry-After: $out"
  # 3 MB fits in the 3.58 MB left only once the chunked request has returned what it charged
  out="$(py post /act/bb-none:act 3000000 '')"
  [ "$(status_of "$out")" = 404 ] && ok "C11 the refused request returned its charge: a 3 MB POST is admitted (404)" || bad "C11 wanted 404, got: $out"

  [ -z "$(curl -s -o /dev/null -w '%{http_code}' "$B/healthz" | grep -v 200)" ] && ok "C3 /healthz is served" || bad "C3 /healthz not served"
  out="$(py sse /act/bb-obj)"
  has "$out" '^STATUS HTTP/1.1 200' && has "$out" '^OPEN$' && ok "C3 a bodiless SSE subscribe is served and stays open" || bad "C3 SSE subscribe: $out"
  [ "$(curl -s "$B/act/bb-blob")" = "blob-bytes" ] && ok "C3 a blob GET returns its bytes" || bad "C3 blob GET"

  say "[$label] once the holder is cut the budget is free again"
  wait "$HOLDER" 2>/dev/null; HOLDER=
  has "$(cat "$WORK/holder.out")" '^STATUS HTTP/1.1 408' && ok "the stalled holder was cut with 408" || bad "the holder was not cut with 408: $(cat "$WORK/holder.out")"
  out="$(py post /act/bb-none:act "$BODY" '')"
  [ "$(status_of "$out")" = 404 ] && ok "C4 the same POST is admitted (404 verb-not-deployed)" || bad "C4 wanted 404, got: $out"

  say "[$label] an async operation's input stays charged until it ends"
  dc="$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=bb:spin&kind=action&fuel=100000000000000&wall_ms=5000")"
  [ "$dc" = 201 ] && ok "deploy the spinner (HTTP $dc)" || bad "deploy the spinner — wanted 201, got $dc"
  out="$(py post /act/bb:spin "$BODY" 'loop ' async)"
  [ "$(status_of "$out")" = 202 ] && ok "C5 respond-async answers 202" || bad "C5 wanted 202, got: $out"
  opid="$(printf '%s\n' "$out" | sed -n 's/.*"name": *"operations\/\([^"]*\)".*/\1/p' | head -1)"
  [ -n "$opid" ] || bad "C5 no operation id in: $out"
  out="$(py post /act/bb-none:act "$BODY" '' early)"
  [ "$(status_of "$out")" = 503 ] && ok "C5 a 9 MB POST while the operation holds its input is 503" || bad "C5 wanted 503, got: $out"
  done_=
  for _ in $(seq 1 200); do
    curl -s "$B/operations/$opid" | grep -qE '"done": *true' && { done_=1; break; }
    sleep 0.2
  done
  [ -n "$done_" ] && ok "C5 the operation finished" || bad "C5 the operation never finished"
  out="$(py post /act/bb-none:act "$BODY" '')"
  [ "$(status_of "$out")" = 404 ] && ok "C5 the input's charge is returned: the POST is admitted (404)" || bad "C5 wanted 404 after the operation, got: $out"
}

anon_matrix() {
  local label="$1"; shift
  local alice bob out i n h
  alice="$(mint alice)"; bob="$(mint bob)"

  say "[$label] S1/S2: a stalled anonymous body keeps a second anonymous body out; authenticated callers are not affected"
  anon_host "$@" || return
  hold_n 1 10000000 "$BODY" $((TMO_MS/1000 + 12)) || return
  sleep 1
  out="$(py post /act/bb-none:act "$BODY" '' expect)"
  [ "$(status_of "$out")" = 429 ] && ok "S1 a second anonymous 9 MB POST is 429" || bad "S1 wanted 429, got: $out"
  has "$out" '"restact_code": *"quota"' && ok "S1 restact_code quota" || bad "S1 lacks restact_code quota: $out"
  has "$out" '^RETRY-AFTER 1$' && ok "S1 Retry-After: 1" || bad "S1 lacks Retry-After: 1: $out"
  has "$out" '^CONTINUE no$' && ok "S1 refused before any 100 Continue" || bad "S1 the host invited the body: $out"
  # alice's POST runs while the second anonymous holder is still in flight, so a missing share shows as a 503 here
  hold_n 2 10000000 "$BODY" 5 || return
  sleep 1
  out="$(py post /act/bb-none:act "$BODY" '' "$(AUTH "$alice")")"
  [ "$(status_of "$out")" = 404 ] && ok "S1 alice's 9 MB POST is admitted (404 verb-not-deployed)" || bad "S1 wanted 404 for alice, got: $out"
  has "$(cat "$WORK/h2.out")" '^STATUS HTTP/1.1 429' && ok "S1 a second anonymous holder is refused, not held" || bad "S1 the second holder was not refused: $(cat "$WORK/h2.out")"
  stop_holders; sleep 0.5
  hold_n 1 10000000 "$BODY" $((TMO_MS/1000 + 12)) || return
  sleep 1
  out="$(py post /act/bb-none:act "$BODY" '' expect 'hdr=Authorization: Bearer junk.junk.junk')"
  [ "$(status_of "$out")" = 429 ] && ok "S2 a junk bearer is classed anonymous: 429" || bad "S2 wanted 429, got: $out"
  has "$out" '^CONTINUE no$' && ok "S2 refused before any 100 Continue" || bad "S2 the host invited the body: $out"
  stop_holders

  say "[$label] S4: RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS=off keeps both anonymous holders (control)"
  anon_host RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS=off "$@" || return
  hold_n 1 10000000 "$BODY" $((TMO_MS/1000 + 12)) || return
  sleep 1
  hold_n 2 10000000 "$BODY" 2 || return
  wait "${HP[2]}" 2>/dev/null
  has "$(cat "$WORK/h2.out")" '^HELD' && ok "S4 =off: the second anonymous holder holds" || bad "S4 =off: the second holder did not hold: $(cat "$WORK/h2.out")"
  stop_holders

  say "[$label] S3: an open host has no anonymous shares"
  start_host RESTACT_MAX_INFLIGHT_BODY_BYTES=$((FLOOR*2)) "$@" || return
  grep -q 'anonymous shares: inactive' "$LOG" && ok "S3 the boot line says anonymous shares: inactive" || bad "S3 no 'anonymous shares: inactive' boot line"
  hold_n 1 10000000 "$BODY" $((TMO_MS/1000 + 12)) || return
  sleep 1
  hold_n 2 10000000 "$BODY" 2 || return
  wait "${HP[2]}" 2>/dev/null
  has "$(cat "$WORK/h2.out")" '^HELD' && ok "S3 two anonymous 9 MB holders both hold on an open host" || bad "S3 the second holder did not hold: $(cat "$WORK/h2.out")"
  stop_holders

  for n in on off; do
    say "[$label] S5/S6: RESTACT_MAX_INFLIGHT=4, the anonymous slot share ($n)"
    if [ "$n" = on ]; then anon_host RESTACT_MAX_INFLIGHT=4 "$@" || return
    else anon_host RESTACT_MAX_INFLIGHT=4 RESTACT_MAX_INFLIGHT_ANONYMOUS=off "$@" || return; fi
    for i in 1 2 3 4; do hold_n "$i" 1024 512 $((TMO_MS/1000 + 12)) || return; done
    sleep 1
    if [ "$n" = on ]; then
      for i in 1 2; do [ ! -s "$WORK/h$i.out" ] && ok "S5 anonymous holder $i holds a slot" || bad "S5 holder $i was answered: $(cat "$WORK/h$i.out")"; done
      for i in 3 4; do
        h="$(cat "$WORK/h$i.out")"
        has "$h" '^STATUS HTTP/1.1 429' && has "$h" '"restact_code": *"quota"' && has "$h" '^RETRY-AFTER 1$' \
          && ok "S5 anonymous request $i is 429 quota at once" || bad "S5 request $i wanted 429 quota with Retry-After: 1, got: $h"
      done
      out="$(curl -s -o /dev/null -m 2 -w '%{http_code}' -X POST -H "Authorization: Bearer $alice" -H 'Content-Type: text/plain' -d x "$B/act/bb-none:act")"
      [ "$out" = 404 ] && ok "S5 alice's POST is answered within 2 s (404)" || bad "S5 alice wanted 404 within 2 s, got $out"
      out="$(curl -s -o /dev/null -m 2 -w '%{http_code}' "$B/healthz")"
      [ "$out" = 200 ] && ok "S5 /healthz is answered within 2 s (200)" || bad "S5 /healthz wanted 200 within 2 s, got $out"
    else
      for i in 1 2 3 4; do [ ! -s "$WORK/h$i.out" ] && ok "S6 =off: anonymous holder $i holds" || bad "S6 =off: holder $i was answered: $(cat "$WORK/h$i.out")"; done
    fi
    stop_holders
  done

  say "[$label] S8: body-incomplete lines name the authenticated subject and the path without its query"
  anon_host RESTACT_ACCESS_LOG=1 "$@" || return
  out="$(py post /act/bb-none:act 1024 '' "$(AUTH "$alice")")"
  [ "$(status_of "$out")" = 404 ] && ok "S8 alice's completed 1 KB POST is 404" || bad "S8 wanted 404, got: $out"
  for i in 1 2; do hold_n "$i" 10000000 "$BODY" $((TMO_MS/1000 + 12)) "$(AUTH "$bob")" 'path=/act/bb-none:act?input=marker' || return; done
  sleep 1
  out="$(py post /act/bb-none:act "$BODY" '' "$(AUTH "$alice")" early)"
  [ "$(status_of "$out")" = 503 ] && ok "S8 alice's 9 MB POST beside bob's holders is 503 (the intercept fired)" || bad "S8 wanted 503, got: $out"
  rm -f "$WORK/close3"
  hold_n 3 2000000 1000000 $((TMO_MS/1000 + 12)) "close=$WORK/close3" || return
  sleep 1; : >"$WORK/close3"
  wait "${HP[3]}" 2>/dev/null
  has "$(cat "$WORK/h3.out")" '^CLOSED-BY-US' && ok "S8 the anonymous holder closed its socket" || bad "S8 the anonymous holder did not close: $(cat "$WORK/h3.out")"
  for i in 1 2; do
    wait "${HP[i]}" 2>/dev/null
    has "$(cat "$WORK/h$i.out")" '^STATUS HTTP/1.1 408' && ok "S8 bob's holder $i was cut with 408" || bad "S8 bob's holder $i was not cut: $(cat "$WORK/h$i.out")"
  done
  sleep 0.5
  h="$(grep 'body-incomplete' "$LOG")"
  [ "$(printf '%s\n' "$h" | grep -c 'subject=alice')" = 1 ] && ok "S8 one body-incomplete line names alice (the refusal, not the completed POST)" || bad "S8 wanted one subject=alice line, got: $h"
  [ "$(printf '%s\n' "$h" | grep -c 'subject=bob')" = 2 ] && ok "S8 two body-incomplete lines name bob" || bad "S8 wanted two subject=bob lines, got: $h"
  [ "$(printf '%s\n' "$h" | grep -c 'subject=anonymous')" = 0 ] && ok "S8 no body-incomplete line for the anonymous holder" || bad "S8 an anonymous drop was logged: $h"
  [ "$(printf '%s\n' "$h" | grep -c 'path=[^ ?]\+ ')" = 3 ] && ! printf '%s\n' "$h" | grep -qE '\?|input|marker' \
    && ok "S8 each line carries a path with no query" || bad "S8 a line lacks a path or carries the query: $h"
  stop_holders
}

# mcp_body KIND N FILE : a tools/call whose arguments are N small objects (KIND objects) or one long string of 8 * N characters (KIND string).
mcp_body() {
  case "$1" in
    objects) awk -v n="$2" 'BEGIN{printf "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"nope\",\"arguments\":{\"v\":["; for(i=0;i<n;i++) printf "%s{\"a\":0}", (i?",":""); printf "]}}}"}' >"$3" ;;
    string)  awk -v n="$2" 'BEGIN{printf "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"nope\",\"arguments\":{\"v\":\""; for(i=0;i<n*8-2;i++) printf "a"; printf "\"}}}"}' >"$3" ;;
  esac
}
# mcp_post FILE [BEARER] : status on stdout, the response headers in $WORK/mcp.h and the body in $WORK/mcp.b.
mcp_post() {
  local auth=(); [ -n "${2:-}" ] && auth=(-H "Authorization: Bearer $2")
  curl -s -D "$WORK/mcp.h" -o "$WORK/mcp.b" -w '%{http_code}' -X POST -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
    ${auth[@]+"${auth[@]}"} --data-binary @"$1" "$B/mcp"
}
mcp_matrix() {
  local label="$1"; shift
  local alice c
  alice="$(mint alice)"
  say "[$label] M1: /mcp charges an estimate of its parsed body to the body budget"
  start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit RESTACT_MCP=1 RESTACT_ACCESS_LOG=1 RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS=$FLOOR "$@" || return
  mcp_body objects 20000 "$WORK/mcp-objects.json"
  mcp_body objects 4000 "$WORK/mcp-some.json"
  mcp_body string 20000 "$WORK/mcp-string.json"
  printf '%s' '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' >"$WORK/mcp-small.json"
  c="$(mcp_post "$WORK/mcp-small.json")"
  case "$c" in 2??) ok "M1 a small /mcp request is served ($c)";; *) bad "M1 a small /mcp request wanted 2xx, got $c: $(head -c 200 "$WORK/mcp.b")";; esac
  c="$(mcp_post "$WORK/mcp-string.json")"
  case "$c" in 2??) ok "M1 a tools/call with one long string value is served ($c)";; *) bad "M1 the string body wanted 2xx, got $c: $(head -c 200 "$WORK/mcp.b")";; esac
  # A charge past the whole budget can never be taken: 413, and no Retry-After.
  c="$(mcp_post "$WORK/mcp-objects.json")"
  [ "$c" = 413 ] && ok "M1 a body whose charge exceeds the budget is 413" || bad "M1 the large charge wanted 413, got $c: $(head -c 200 "$WORK/mcp.b")"
  grep -qi '^retry-after' "$WORK/mcp.h" && bad "M1 the 413 carries Retry-After" || ok "M1 the 413 has no Retry-After"
  c="$(mcp_post "$WORK/mcp-objects.json" "$alice")"
  [ "$c" = 413 ] && ok "M1 the same body from a verified caller is 413" || bad "M1 the large charge from alice wanted 413, got $c: $(head -c 200 "$WORK/mcp.b")"
  grep -q 'body-incomplete.*subject=alice\|subject=alice.*body-incomplete' "$LOG" && ok "M1 the verified caller's refusal leaves a body-incomplete line" || bad "M1 no body-incomplete line for alice in $LOG"
  # A charge that fits an idle node waits behind a stalled body: 429 against the share, 503 against the node.
  c="$(mcp_post "$WORK/mcp-some.json")"
  case "$c" in 2??) ok "M1 a charge that fits is served on an idle node ($c)";; *) bad "M1 the mid body wanted 2xx on an idle node, got $c: $(head -c 200 "$WORK/mcp.b")";; esac
  hold_n 1 10000000 "$BODY" $((TMO_MS/1000 + 12)) || return
  sleep 1
  c="$(mcp_post "$WORK/mcp-some.json")"
  [ "$c" = 429 ] && ok "M1 beside a stalled body the share refuses it: 429" || bad "M1 the mid body wanted 429, got $c: $(head -c 200 "$WORK/mcp.b")"
  grep -q '"restact_code": *"quota"' "$WORK/mcp.b" && ok "M1 restact_code quota" || bad "M1 the 429 lacks restact_code quota: $(head -c 200 "$WORK/mcp.b")"
  grep -qi '^retry-after: 1' "$WORK/mcp.h" && ok "M1 Retry-After: 1" || bad "M1 the 429 lacks Retry-After: 1"
  c="$(mcp_post "$WORK/mcp-some.json" "$alice")"
  [ "$c" = 503 ] && ok "M1 beside a stalled body the node refuses a verified caller: 503" || bad "M1 the mid body from alice wanted 503, got $c: $(head -c 200 "$WORK/mcp.b")"
  grep -q '"restact_code": *"unavailable"' "$WORK/mcp.b" && ok "M1 restact_code unavailable" || bad "M1 the 503 lacks restact_code unavailable: $(head -c 200 "$WORK/mcp.b")"
  grep -qi '^retry-after: 1' "$WORK/mcp.h" && ok "M1 Retry-After: 1 on the 503" || bad "M1 the 503 lacks Retry-After: 1"
  stop_holders; sleep 1
  c="$(mcp_post "$WORK/mcp-some.json")"
  case "$c" in 2??) ok "M1 a refusal returns its charge: the mid body is served once the stalled body is gone ($c)";; *) bad "M1 after the holder the mid body wanted 2xx, got $c";; esac
}

say "boot refusals (a malformed value is fatal, never a silent default)"
for v in "12MiB" "" "12582911" "-1"; do refuse_boot RESTACT_MAX_INFLIGHT_BODY_BYTES "$v" "refusing to start"; done
# C10: a malformed limit variable refuses boot.
for n in RESTACT_MAX_INFLIGHT RESTACT_REQUEST_TIMEOUT_MS RESTACT_MAX_WASM_INFLIGHT; do
  for v in abc 12x -1 ""; do refuse_boot "$n" "$v"; done
done
# a count above tokio's permit ceiling is a refusal naming the variable, not a panic
for n in RESTACT_MAX_INFLIGHT RESTACT_MAX_WASM_INFLIGHT; do refuse_boot "$n" 9223372036854775807 "refusing to start"; done

# S7: a malformed share variable refuses boot, naming it.
for n in RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS RESTACT_MAX_INFLIGHT_ANONYMOUS; do
  for v in "" -1 1e3; do refuse_boot "$n" "$v" "refusing to start"; done
done
refuse_boot RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS 12MiB "refusing to start"
refuse_boot RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS 12582911 "refusing to start"
refuse_boot RESTACT_MAX_INFLIGHT_ANONYMOUS OFF "refusing to start"

matrix inproc
matrix isolation RESTACT_ISOLATION=process
anon_matrix inproc
anon_matrix isolation RESTACT_ISOLATION=process
mcp_matrix inproc
mcp_matrix isolation RESTACT_ISOLATION=process

say "[inproc] RESTACT_MAX_INFLIGHT=0 RESTACT_REQUEST_TIMEOUT_MS=0: the budget still bounds the bytes"
start_host RESTACT_MAX_INFLIGHT=0 RESTACT_REQUEST_TIMEOUT_MS=0 && {
  grep -E 'RESTACT_MAX_INFLIGHT_BODY_BYTES' "$LOG" | grep -q 'RESTACT_REQUEST_TIMEOUT_MS' && ok "C6 the boot log warns about a body deadline of 0" || bad "C6 no boot warning naming both variables"
  hold_start 10000000 "$BODY" 60 && {
    out="$(py post /act/bb-none:act "$BODY" '' early)"
    [ "$(status_of "$out")" = 503 ] && ok "C6 a 9 MB POST is 503 with no request cap and no deadline" || bad "C6 wanted 503, got: $out"
    stop_holder
    got=
    for _ in $(seq 1 25); do
      out="$(py post /act/bb-none:act "$BODY" '')"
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
      out="$(py post /act/bb-none:act "$BODY" '')"
      [ "$(status_of "$out")" = 404 ] && ok "C7/C8 =$v: a 9 MB POST beside a stalled 9 MB body is admitted (404)" || bad "C7/C8 =$v wanted 404, got: $out"
      stop_holder
    }
  }
done

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
