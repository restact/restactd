#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080; the probe listener
# takes the next port.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Connection bounds, black-box: a cap on open connections (reset at accept), a header-read deadline
# that also closes idle keep-alive connections, a send-stall deadline, the request-head limit, the
# open-file raise, the loopback probe listener, a per-source share of the cap (Boot S) and the boot
# refusals of every new variable. Boot D is the bounded stop on SIGTERM: what ends at once, what is delivered, what is
# cut at the drain deadline or by a second signal, and what is never started. Boots A, B, S and D run on both executor
# backends; the refusal, open-file and Boot C cells run once.
# Guards that hold with or without their bound: B9 (the head limit must not fall below the largest servable deploy),
# B10 (graceful shutdown delivers an in-flight request), H (a request that runs to its timeout still gets its 504),
# I (a partial head on the probe listener) and J (a respond-async operation running at the signal).
set -u
# relay is the last stage of every cell pipeline; without lastpipe it runs in a subshell and its
# ok/bad calls never reach the tally or the exit code.
shopt -s lastpipe

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 1
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

PORT=$RESTACT_TEST_PORT
PPORT=$((RESTACT_TEST_PORT + 1))
B=127.0.0.1:$PORT
BIN=./target/debug/restactd
PASS=0; FAIL=0; HOST=; DATA=; SKIP=0; HC_ARGS=; AUX=
. scripts/lib/mono.sh
LOG="$(mktemp "${TMPDIR:-/tmp}/restact-conn.XXXXXX.log")"
CELLS="$(mktemp "${TMPDIR:-/tmp}/restact-conn.XXXXXX.py")"
HOLDOUT="$(mktemp "${TMPDIR:-/tmp}/restact-conn.XXXXXX.hold")"

say()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()   { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad()  { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
skip() { SKIP=$((SKIP+1)); printf '  \033[33mSKIP\033[0m %s\n' "$*"; }
# A host still draining after 10 s is killed outright, so a stuck stop fails its cell and never hangs the suite.
stop_host() {
  [ -n "$HOST" ] || return 0
  kill "$HOST" 2>/dev/null
  local n=0
  while kill -0 "$HOST" 2>/dev/null && [ "$n" -lt 100 ]; do sleep 0.1; n=$((n+1)); done
  kill -9 "$HOST" 2>/dev/null
  wait "$HOST" 2>/dev/null
  HOST=
}
cleanup() {
  stop_host; test_host_kill_port; test_host_kill_port "$PPORT"
  [ -z "$DATA" ] || rm -rf "$DATA"
  [ -z "$AUX" ] || rm -rf "$AUX"
  rm -f "$CELLS" "$HOLDOUT"
  if [ "$FAIL" -gt 0 ]; then echo "--- host log (tail) ---"; grep -niE 'fail|error|panic' "$LOG" | tail -30; tail -15 "$LOG"; fi
  rm -f "$LOG"
}
trap cleanup EXIT

command -v python3 >/dev/null 2>&1 || { echo "FAIL: python3 is needed for the raw-socket client"; exit 1; }
command -v lsof >/dev/null 2>&1 || { echo "FAIL: lsof is needed for the port-scoped cleanup"; exit 1; }

# A python cell prints `OK <what>` / `BAD <what>` / `SKIP <what>` lines; relay them.
relay() {
  local line
  while IFS= read -r line; do
    case "$line" in
      "OK "*)   ok "${line#OK }" ;;
      "BAD "*)  bad "${line#BAD }" ;;
      "SKIP "*) skip "${line#SKIP }" ;;
      *)        printf '      %s\n' "$line" ;;
    esac
  done
}

# Run one python cell; a cell that dies (traceback, bad arguments) is a failure too.
cell() {
  python3 "$CELLS" "$@" 2>&1 | relay
  local rc=${PIPESTATUS[0]}
  [ "$rc" -eq 0 ] || bad "cell $1 exited $rc"
}

cat >"$CELLS" <<'PY'
import os, resource, select, signal, socket, subprocess, sys, time, json, urllib.parse, urllib.request

def wait_readable(s, t):
    # poll, not select: cell C holds more than 1024 descriptors.
    p = select.poll(); p.register(s, select.POLLIN | select.POLLHUP | select.POLLERR)
    return (p.poll(int(t * 1000)), None, None)

H = "127.0.0.1"
out = lambda k, m: print(f"{k} {m}", flush=True)
ok = lambda m: out("OK", m)
bad = lambda m: out("BAD", m)

def over_cap(port):
    """Connect to a full listener. The server resets at accept, so the reset can land before
    connect() returns: that is a refusal too. Returns (source port, socket or None)."""
    s = socket.socket(); s.bind((H, 0)); sp = s.getsockname()[1]
    try: s.connect((H, port))
    except (ConnectionResetError, ConnectionAbortedError, BrokenPipeError): s.close(); return sp, None
    # A refused connect (nothing listening) is not a cap refusal: it raises and fails the cell.
    return sp, s

def conn(port, rcvbuf=None):
    s = socket.socket()
    if rcvbuf: s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, rcvbuf)
    s.connect((H, port))
    return s

def head(path, extra="", ver="1.1", method="GET", port=0):
    return f"{method} {path} HTTP/{ver}\r\nHost: {H}:{port}\r\n{extra}\r\n".encode()

def recv_all_until_closed(s, bound):
    """(bytes, closed, seconds). closed is True on EOF or a reset."""
    t0 = time.monotonic(); seen = b""
    while time.monotonic() - t0 < bound:
        r, _, _ = wait_readable(s, 0.25)
        if not r: continue
        try: d = s.recv(65536)
        except OSError: return seen, True, time.monotonic() - t0
        if not d: return seen, True, time.monotonic() - t0
        seen += d
    return seen, False, time.monotonic() - t0

def read_response(s, bound=30):
    """One response with a Content-Length body -> (status line, body) or (None, partial)."""
    t0 = time.monotonic(); buf = b""
    while time.monotonic() - t0 < bound:
        i = buf.find(b"\r\n\r\n")
        if i >= 0:
            hd = buf[:i].decode("latin1"); n = 0
            for l in hd.split("\r\n")[1:]:
                k, _, v = l.partition(":")
                if k.strip().lower() == "content-length": n = int(v.strip())
            if len(buf) >= i + 4 + n: return hd.split("\r\n")[0], buf[i+4:i+4+n]
        r, _, _ = wait_readable(s, 0.25)
        if r:
            try: d = s.recv(65536)
            except OSError: return None, buf
            if not d: return None, buf
            buf += d
    return None, buf

def healthz(port, bound=5):
    try:
        s = conn(port); s.sendall(head("/healthz", "Connection: close\r\n", port=port))
        st, _ = read_response(s, bound); s.close()
        return st
    except OSError:
        return None

def wait_healthy(port, bound=20):
    t0 = time.monotonic()
    while time.monotonic() - t0 < bound:
        if (healthz(port) or "").startswith("HTTP/1.1 200"): return True
        time.sleep(0.2)
    return False

def send_tolerant(s, data):
    """The server may answer and reset before the whole head is written."""
    try: s.sendall(data)
    except OSError: pass

def refused(port, bound=10):
    """A connection that is reset or closed with no HTTP bytes inside `bound` seconds."""
    _, s = over_cap(port)
    if s is None: return True
    send_tolerant(s, head("/healthz", "Connection: close\r\n", port=port))
    seen, closed, _ = recv_all_until_closed(s, bound); s.close()
    return closed and b"HTTP/" not in seen

def pad_head(n, kib=8, path="/healthz", port=0):
    h = f"GET {path} HTTP/1.1\r\nHost: {H}:{port}\r\n"
    for i in range(n): h += f"X-Pad-{i}: {'a' * (kib * 1024)}\r\n"
    return (h + "\r\n").encode()

def tcp_wmem_max():
    try: return int(open("/proc/sys/net/ipv4/tcp_wmem").read().split()[2])
    except Exception: return 0

class FillTimeout(Exception): pass

def peek_alive(s):
    """True when the connection is open with nothing to read; a reset or EOF means the server turned it away."""
    try: return s.recv(1, socket.MSG_PEEK | socket.MSG_DONTWAIT) != b""
    except BlockingIOError: return True
    except OSError: return False

def fill(port, n, bound=20):
    """Open n silent connections and prove the server counted every one. A closed connection frees
    its slot asynchronously, so one opened right after may be reset at accept unnoticed, and a later
    'the next one is refused' check would then see it served. Close, wait, and reopen until all n
    survive; a listener that refuses the connect is not retried."""
    t0 = time.monotonic()
    while True:
        socks = []
        try:
            for _ in range(n): socks.append(conn(port))
        except ConnectionRefusedError:
            for s in socks: s.close()
            raise
        except OSError: pass
        time.sleep(0.3)
        if len(socks) == n and all(peek_alive(s) for s in socks): return socks
        for s in socks: s.close()
        if time.monotonic() - t0 >= bound:
            raise FillTimeout(f"could not hold {n} counted connections on :{port} within {bound}s")
        time.sleep(0.3)

def cell_hold(port, n):
    """Open n idle connections, report whether a further connection is refused, then wait to be killed."""
    try: hold = fill(port, n)
    except (FillTimeout, OSError) as e:
        print(f"FILLFAIL {e}", flush=True); return
    print("FULL" if refused(port) else "NOTFULL", flush=True)
    print("READY", flush=True)
    time.sleep(120)

def ninth(port, ports):
    """One connection over a full cap: (bytes seen, closed). A reset at connect is closed with no bytes."""
    sp, s = over_cap(port); ports.append(sp)
    if s is None: return b"", True
    send_tolerant(s, head("/healthz", port=port))
    seen, closed, _ = recv_all_until_closed(s, 10); s.close()
    return seen, closed

def cell_A(port, pport, srcports):
    hold = []
    def open_n(n): hold.extend(fill(port, n))
    def close_all():
        for s in hold:
            try: s.close()
            except OSError: pass
        hold.clear()
    ports = []
    open_n(8)
    seen, closed = ninth(port, ports)
    if closed and b"HTTP/" not in seen: ok("A1 the ninth connection is reset with no HTTP bytes")
    else: bad(f"A1 the ninth connection was not refused (closed={closed}, saw {seen[:40]!r})")
    hold[0].sendall(head("/healthz", port=port)); st, _ = read_response(hold[0])
    ok("A2 a counted connection is served") if st and st.startswith("HTTP/1.1 200") else bad(f"A2 holder got {st}")
    hold.pop(0).close()
    t0 = time.monotonic(); st = None
    while time.monotonic() - t0 < 20 and not (st or "").startswith("HTTP/1.1 200"):
        st = healthz(port); time.sleep(0.2)
    ok("A3 closing a holder frees a slot") if (st or "").startswith("HTTP/1.1 200") else bad("A3 no slot after a holder closed")
    close_all()
    leaked = None
    for rnd in range(20):
        if not wait_healthy(port, 20): leaked = f"round {rnd}: no probe 200 after closing all"; break
        try: open_n(8)
        except FillTimeout as e: leaked = f"round {rnd}: {e}"; break
        close_all()
    if leaked is None and not wait_healthy(port, 20): leaked = "no probe 200 after the last round"
    if leaked is None:
        for i in range(50):
            if not (healthz(port) or "").startswith("HTTP/1.1 200"): leaked = f"sequential request {i} failed"; break
    if leaked is None:
        try:
            open_n(8); seen, closed = ninth(port, ports)
            if not (closed and b"HTTP/" not in seen): leaked = "after the rounds the ninth connection was served"
        except FillTimeout as e: leaked = f"after the rounds: {e}"
        close_all()
    ok("A4 no permit leaks over 20 open/close rounds") if leaked is None else bad(f"A4 {leaked}")
    # A5: a keep-alive connection that completed a request is counted too.
    wait_healthy(port, 20)
    open_n(7); k = conn(port); k.sendall(head("/healthz", port=port)); read_response(k); hold.append(k)
    seen, closed = ninth(port, ports); close_all()
    ok("A5 an idle keep-alive connection counts toward the cap") if closed and b"HTTP/" not in seen else bad("A5 the ninth connection was served with seven holders plus a keep-alive one")
    # A6: a burst of refusals, for the log throttle; the client ports go out for the log check.
    wait_healthy(port, 20)
    open(srcports, "w").write("\n".join(map(str, ports)) + "\n")
    print("BURST-START", flush=True)
    open_n(8); burst = []
    t0 = time.monotonic()
    for _ in range(20):
        sp, s = over_cap(port); burst.append(sp)
        if s is not None: s.close()
        time.sleep(0.05)
    open(srcports, "a").write("\n".join(map(str, burst)) + "\n")
    print("BURST-END", flush=True)
    close_all()

def cell_probe(port, pport):
    try: hold = fill(port, 8)
    except (FillTimeout, OSError) as e:
        bad(f"P1 could not fill the main listener: {e}"); return
    full = refused(port)
    ok("P1 the main listener's cap is full") if full else bad("P1 the main listener's cap was not full")
    for path, want in (("/healthz", "200"), ("/readyz", "200"), ("/act/anything", "404")):
        try:
            s = conn(pport); s.sendall(head(path, "Connection: close\r\n", port=pport)); st, _ = read_response(s, 10); s.close()
        except OSError as e:
            st = f"error {e}"
        ok(f"P2 probe listener {path} -> {want}") if st and f" {want}" in st else bad(f"P2 probe listener {path}: wanted {want}, got {st}")
    # P2's closed connections release their slots asynchronously; fill() retries until all eight count.
    try:
        probes = fill(pport, 8)
        r9 = refused(pport)
        ok("P3 the probe listener's own cap of 8 holds") if r9 else bad("P3 a ninth probe connection was served")
    except FillTimeout as e:
        bad(f"P3 eight probe connections were never all held: {e}")
    except OSError as e:
        bad(f"P3 probe listener not reachable: {e}")
    st = healthz(port, 3)
    ok("P4 the main cap is independent of the probe's") if not st else bad(f"P4 the full main listener answered: {st}")

def cell_S(port):
    """A share of 4 per source: the fifth connection from 127.0.0.1 is reset with no bytes, while another source is served."""
    try: hold = fill(port, 4)
    except (FillTimeout, OSError) as e:
        bad(f"S1 could not hold four connections from one source: {e}"); return
    hold[0].sendall(head("/healthz", port=port)); st, _ = read_response(hold[0])
    ok("S1 a source's connections within its share are served") if (st or "").startswith("HTTP/1.1 200") else bad(f"S1 a holder got {st}")
    seen, closed = ninth(port, [])
    ok("S2 the fifth connection from one source is reset with no HTTP bytes") if closed and b"HTTP/" not in seen else bad(f"S2 the fifth connection was not refused (closed={closed}, saw {seen[:40]!r})")
    s = socket.socket()
    try: s.bind(("127.0.0.2", 0))
    except OSError:
        print("SKIP S3 127.0.0.2 cannot be bound here"); return
    s.connect((H, port)); s.sendall(head("/healthz", "Connection: close\r\n", port=port))
    st, _ = read_response(s, 10); s.close()
    ok("S3 a second source is served while the first is at its share") if (st or "").startswith("HTTP/1.1 200") else bad(f"S3 the second source got {st}")
    hold.pop().close()
    t0 = time.monotonic(); st = None
    while time.monotonic() - t0 < 20 and not (st or "").startswith("HTTP/1.1 200"):
        st = healthz(port); time.sleep(0.2)
    ok("S4 closing a connection frees the source a slot") if (st or "").startswith("HTTP/1.1 200") else bad("S4 no slot after a holder closed")

def cell_B1(port):
    t0 = time.monotonic(); s = conn(port)
    seen, closed, _ = recv_all_until_closed(s, 20); dt = time.monotonic() - t0
    if not closed: bad("B1 a zero-byte connection was still open after 20 s")
    elif dt < 1.0: bad(f"B1 closed too early, after {dt:.1f}s (deadline 2 s)")
    else: ok(f"B1 a zero-byte connection is closed by the deadline ({dt:.1f}s)")

def cell_B2(port):
    s = conn(port); s.sendall(b"GET /healthz HTTP/1.1\r\nHost: x\r\nX-Slow: "); t0 = time.monotonic(); seen = b""; closed = False
    while time.monotonic() - t0 < 20 and not closed:
        try: s.sendall(b"a")
        except OSError: closed = True; break
        r, _, _ = wait_readable(s, 0.5)
        if r:
            try: d = s.recv(4096)
            except OSError: d = b""
            if not d: closed = True
            seen += d
    ok("B2 a slowloris head is cut") if closed and b"200" not in seen else bad(f"B2 slowloris not cut (closed={closed}, saw {seen[:40]!r})")

def cell_B3(port):
    s = conn(port); s.sendall(head("/healthz", port=port)); st, _ = read_response(s)
    if not (st or "").startswith("HTTP/1.1 200"): bad(f"B3 first request failed: {st}"); return
    seen, closed, dt = recv_all_until_closed(s, 20)
    ok(f"B3 an idle keep-alive connection is closed ({dt:.1f}s)") if closed else bad("B3 an idle keep-alive connection was not closed within 20 s")

def put(port, path, body, ctype="application/json"):
    s = conn(port); s.sendall(head(path, f"Content-Type: {ctype}\r\nContent-Length: {len(body)}\r\nConnection: close\r\n", method="PUT", port=port) + body)
    st, _ = read_response(s, 60); s.close(); return st

def cell_B4(port):
    st = put(port, "/act/conn/sse", b'{"a":"1"}')
    if not (st or "").startswith("HTTP/1.1 2"): bad(f"B4 could not create the object: {st}"); return
    s = conn(port); s.sendall(head("/act/conn/sse", "Accept: text/event-stream\r\n", port=port))
    t0 = time.monotonic(); seen = b""; eof = False
    while time.monotonic() - t0 < 5:
        r, _, _ = wait_readable(s, 0.25)
        if r:
            try: d = s.recv(4096)
            except OSError: d = b""
            if not d: eof = True; break
            seen += d
    ok("B4 an SSE subscription outlives the header deadline") if not eof and seen.startswith(b"HTTP/1.1 200") else bad(f"B4 the stream closed or never started (eof={eof}, saw {seen[:60]!r})")

def cell_B5(port):
    body = b'{"v":"' + b"a" * 12 + b'"}'
    s = conn(port); s.sendall(head("/act/conn/slow", f"Content-Type: application/json\r\nContent-Length: {len(body)}\r\n", method="PUT", port=port))
    for i in range(len(body)): s.sendall(body[i:i+1]); time.sleep(0.2)
    st, _ = read_response(s, 30)
    ok(f"B5 a body trickled over 4 s is served ({st})") if (st or "").startswith("HTTP/1.1 2") else bad(f"B5 a slow body was cut or refused: {st}")

def cell_B6(port):
    for n, want in ((34, "HTTP/1.1 431"), (15, "HTTP/1.1 200")):
        s = conn(port); send_tolerant(s, pad_head(n, port=port)); st, _ = read_response(s, 20)
        if st is None:
            # a refused head is reset after the answer is queued
            st = None
        ok(f"B6 {n} 8 KiB headers -> {want[9:]}") if (st or "").startswith(want) else bad(f"B6 {n} 8 KiB headers: wanted {want}, got {st}")
        s.close()

def cell_B7(port):
    if tcp_wmem_max() >= 10 * 1024 * 1024 or tcp_wmem_max() == 0 and os.path.exists("/proc/sys/net/ipv4/tcp_wmem"):
        print("SKIP B7 tcp_wmem max is 10 MiB or more: the kernel could queue the whole blob"); return
    blob = b"b" * (11 * 1024 * 1024)  # under the 12 MiB request-body cap
    st = put(port, "/act/conn/blob", blob, "application/octet-stream")
    if not (st or "").startswith("HTTP/1.1 2"): bad(f"B7 could not store the blob: {st}"); return
    s = conn(port, rcvbuf=4096); s.sendall(head("/act/conn/blob", port=port)); time.sleep(6)
    total = 0; t0 = time.monotonic(); closed = False
    while time.monotonic() - t0 < 30:
        r, _, _ = wait_readable(s, 0.5)
        if not r: continue
        try: d = s.recv(1 << 20)
        except OSError: closed = True; break
        if not d: closed = True; break
        total += len(d)
    ok(f"B7 a stalled reader is cut ({total} bytes read)") if closed and total < 11 * 1024 * 1024 else bad(f"B7 the stalled response was not cut (closed={closed}, read {total})")

def cell_B8(port):
    s = conn(port); s.sendall(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
    seen, closed, _ = recv_all_until_closed(s, 20)
    ok("B8 an h2 preface is refused") if closed and (seen == b"" or seen.startswith(b"HTTP/1.1 ")) else bad(f"B8 h2 preface: closed={closed}, saw {seen[:40]!r}")

def cell_B9(port, wasm):
    disc = json.load(urllib.request.urlopen(urllib.request.Request(f"http://{H}:{port}/.well-known/restact")))
    feats = disc.get("service", {}).get("features", [])
    q = lambda v: urllib.parse.quote(v, safe="")
    def schema(fill): return json.dumps({"type": "object", "description": "日" * fill}, ensure_ascii=False)
    sch = schema(2700)
    assert len(sch.encode()) < 8192, "schema over its own 8 KiB limit"
    parts = [f"verb={q('b9:v')}", "kind=function", f"description={q('é' * 512)}", f"input_schema={q(sch)}",
             f"output_schema={q(sch)}", f"produces={q('text/plain')}"]
    parts += [f"requires={q(t)}" for t in feats]
    def target(n_calls):
        # The server splits `calls` on a raw comma before decoding, so each entry is quoted and the join stays raw.
        calls = ",".join(q(f"b9:c{i:04d}" + "x" * 54) for i in range(n_calls))
        p = parts + ([f"calls={calls}"] if n_calls else [])
        return "/act/modules?" + "&".join(p)
    n = 0
    while n <= 256 and len(target(n)) < 64600: n += 8
    t = target(min(n, 256))
    if not (64512 <= len(t) <= 65534):
        bad(f"B9 fixture: the encoded request target is {len(t)} bytes, outside 64,512..65,534 (builder miss, not a host fault)"); return
    body = open(wasm, "rb").read()
    hdr = "".join(f"X-Pad-{i}: {'a' * 4096}\r\n" for i in range(9))
    s = conn(port)
    s.sendall((f"POST {t} HTTP/1.1\r\nHost: {H}:{port}\r\nContent-Type: application/wasm\r\nContent-Length: {len(body)}\r\n{hdr}\r\n").encode() + body)
    st, rb = read_response(s, 60)
    ok(f"B9 the largest servable deploy ({len(t)}-byte target, 36 KiB of headers) is accepted ({st})") if (st or "").startswith("HTTP/1.1 2") else bad(f"B9 the largest servable deploy was refused: {st} {rb[:200]!r}")

def cell_B10(port, pid):
    body = json.dumps({"v": "d" * 400}).encode()
    s = conn(port)
    s.sendall(head("/act/conn/drain", f"Content-Type: application/json\r\nContent-Length: {len(body)}\r\nExpect: 100-continue\r\n", method="PUT", port=port))
    seen, t0 = b"", time.monotonic()
    while b"HTTP/1.1 100" not in seen and time.monotonic() - t0 < 10:
        r, _, _ = wait_readable(s, 0.25)
        if r:
            d = s.recv(4096)
            if not d: break
            seen += d
    if b"HTTP/1.1 100" not in seen: bad(f"B10 no 100 Continue within 10 s (saw {seen[:60]!r})"); return
    half = len(body) // 2
    s.sendall(body[:half]); os.kill(pid, signal.SIGTERM)
    rest = body[half:]; step = max(1, len(rest) // 10)
    for i in range(0, len(rest), step): s.sendall(rest[i:i+step]); time.sleep(0.2)
    st, _ = read_response(s, 30)
    ok(f"B10 shutdown delivers the in-flight request ({st})") if (st or "").startswith("HTTP/1.1 2") else bad(f"B10 the in-flight request got {st}")
    t0 = time.monotonic(); gone = False
    while time.monotonic() - t0 < 10:
        try: socket.create_connection((H, port), timeout=1).close()
        except OSError: gone = True; break
        time.sleep(0.2)
    ok("B10 a new connection after SIGTERM is refused") if gone else bad("B10 the listener still accepts after SIGTERM")

def cell_C(port):
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    want = 1300
    if hard != resource.RLIM_INFINITY and hard < want: print(f"SKIP C the client cannot raise its own limit to {want}"); return
    resource.setrlimit(resource.RLIMIT_NOFILE, (want if hard == resource.RLIM_INFINITY else min(hard, 4096), hard))
    hold = []
    try:
        for _ in range(1100): hold.append(conn(port))
    except OSError as e:
        bad(f"C could not open 1100 connections: {e}"); return
    time.sleep(1.0)
    st = healthz(port, 10)
    ok("C with the cap off, the 1101st connection is served") if (st or "").startswith("HTTP/1.1 200") else bad(f"C a further connection got {st} (a hidden default cap?)")

# ---- Boot D: the bounded stop. Every wait is bounded, so a host that never exits fails the cell.

def alive(pid):
    """A zombie has exited: its parent shell reaps it after the cell."""
    st = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    return bool(st) and not st.startswith("Z")

def wait_exit(pid, t0, bound):
    """Seconds from t0 to the process's exit, or None if it is alive bound seconds after t0."""
    while time.monotonic() - t0 < bound:
        if not alive(pid): return time.monotonic() - t0
        time.sleep(0.05)
    return None

def sigterm(pid):
    os.kill(pid, signal.SIGTERM); return time.monotonic()

def exits(label, pid, t0, bound, least=0.0):
    dt = wait_exit(pid, t0, bound)
    if dt is None: bad(f"{label}: the host was still running {bound}s after SIGTERM")
    elif dt < least: bad(f"{label}: the host exited after {dt:.1f}s, before the {least:.0f}s the request had")
    else: ok(f"{label}: the host exits ({dt:.1f}s after SIGTERM)")

def read_end(s, bound):
    """(bytes, "eof" | "reset" | "open")."""
    end = time.monotonic() + max(bound, 0.05); seen = b""
    while time.monotonic() < end:
        r, _, _ = wait_readable(s, 0.1)
        if not r: continue
        try: d = s.recv(65536)
        except OSError: return seen, "reset"
        if not d: return seen, "eof"
        seen += d
    return seen, "open"

def response(s, bound=30):
    """(status line, lowercased head, body) of a Content-Length response; status "" when there is none."""
    t0 = time.monotonic(); buf = b""
    while time.monotonic() - t0 < bound:
        i = buf.find(b"\r\n\r\n")
        if i >= 0:
            response.raw_head = buf[:i].decode("latin1"); hd = response.raw_head.lower(); n = 0
            for l in hd.split("\r\n")[1:]:
                k, _, v = l.partition(":")
                if k == "content-length": n = int(v)
            if len(buf) >= i + 4 + n: return hd.split("\r\n")[0], hd, buf[i+4:i+4+n]
        r, _, _ = wait_readable(s, 0.1)
        if r:
            try: d = s.recv(65536)
            except OSError: break
            if not d: break
            buf += d
    return "", "", buf

def request(port, method, path, body=b"", extra="", bound=60):
    s = conn(port)
    s.sendall(head(path, f"Content-Length: {len(body)}\r\nConnection: close\r\n{extra}", method=method, port=port) + body)
    r = response(s, bound); s.close(); return r

def partial_head(port, path="/healthz"):
    s = conn(port); s.sendall(f"GET {path} HTTP/1.1\r\nHost: {H}:{port}\r\nX-Slow: ".encode())
    time.sleep(0.3); return s

def held_put(port, path):
    """A PUT whose head and half body are sent: (socket, the rest of the body)."""
    body = b'{"v":"' + b"a" * 64 + b'"}'
    s = conn(port)
    s.sendall(head(path, f"Content-Type: application/json\r\nContent-Length: {len(body)}\r\n", method="PUT", port=port) + body[:20])
    time.sleep(0.3); return s, body[20:]

def subscribe(port, path):
    s = conn(port); s.sendall(head(path, "Accept: text/event-stream\r\n", port=port))
    buf = b""; t0 = time.monotonic()
    while b"\r\n\r\n" not in buf and time.monotonic() - t0 < 10:
        r, _, _ = wait_readable(s, 0.1)
        if r:
            d = s.recv(4096)
            if not d: break
            buf += d
    head_ = buf.split(b"\r\n\r\n")[0].lower()
    started = buf.startswith(b"HTTP/1.1 200") and b"transfer-encoding: chunked" in head_
    time.sleep(0.2)
    return s, started

def ended_clean(label, s, t0):
    seen, how = read_end(s, t0 + 3 - time.monotonic())
    if how == "eof" and seen.endswith(b"0\r\n\r\n"): ok(f"{label}: the stream ends with its chunked terminator")
    else: bad(f"{label}: the stream did not end cleanly within 3 s of SIGTERM ({how}, tail {seen[-16:]!r})")

def cell_D1(port, pid):
    put(port, "/act/conn", b'{"a":"1"}')
    st = put(port, "/act/conn/drain", b'{"a":"1"}')
    if not (st or "").startswith("HTTP/1.1 2"): bad(f"D1 could not create the object: {st}"); return
    obj, a = subscribe(port, "/act/conn/drain")
    tree, b = subscribe(port, "/act/conn?scope=subtree")
    if not (a and b): bad("D1 a stream did not start"); return
    t0 = sigterm(pid)
    ended_clean("D1 object stream", obj, t0)
    ended_clean("D1 subtree stream", tree, t0)
    exits("D1 with only streams open", pid, t0, 5)

def cell_D2(port, pid):
    s = partial_head(port)
    t0 = sigterm(pid)
    # The 2 s request timeout plus 5 s, with slack for a loaded machine.
    exits("D2 a partial request head", pid, t0, 15, least=6.5)

def cell_D3(port, pid):
    st = put(port, "/act/conn/big", b"x" * (8 * 1024 * 1024), "application/octet-stream")
    if not (st or "").startswith("HTTP/1.1 2"): bad(f"D3 could not store the large object: {st}"); return
    s = conn(port, rcvbuf=4096); s.sendall(head("/act/conn/big", port=port))
    r, _, _ = wait_readable(s, 10)
    if not (r and s.recv(12) == b"HTTP/1.1 200"): bad("D3 the large read did not start"); return
    t0 = sigterm(pid)
    exits("D3 a client that stopped reading", pid, t0, 15, least=6.5)

def cell_D4(port, pid, log):
    s = partial_head(port); source = s.getsockname()[1]
    sigterm(pid); time.sleep(1.5)
    if not alive(pid): bad("D4 the host exited on the first SIGTERM, long before the default deadline"); return
    ok("D4 the first SIGTERM leaves the connection its 65 s")
    t0 = sigterm(pid)
    exits("D4 a second SIGTERM", pid, t0, 5)
    lines = [l for l in open(log, errors="replace") if "closing 1 connection" in l]
    if len(lines) == 1: ok("D4 one log line counts the connection closed")
    else: bad(f"D4 wanted one 'closing 1 connection' line, found {len(lines)}")
    if lines and f"127.0.0.1:{source}" not in lines[0] and str(source) not in lines[0].split("closing")[1]:
        ok("D4 that line names no peer")
    else: bad("D4 no line, or it names the peer")

def cell_D5(port, pid):
    st = put(port, "/act/conn/drain", b'{"a":"1"}')
    stream, started = subscribe(port, "/act/conn/drain")
    if not started: bad(f"D5 the stream did not start (put: {st})"); return
    s, rest = held_put(port, "/act/conn/inflight")
    t0 = sigterm(pid); time.sleep(0.3)
    send_tolerant(s, rest)
    st, _, _ = response(s, 10)
    ok(f"D5 a request in progress at SIGTERM is delivered ({st})") if st.startswith("http/1.1 2") else bad(f"D5 the request in progress got '{st}'")
    ended_clean("D5 the stream open beside it", stream, t0)
    exits("D5 once the request finished", pid, t0, 5)

def refused_stopping(label, r):
    st, hd, body = r
    if st.startswith("http/1.1 503") and "\r\nretry-after: 1" in hd and b'"restact_code":"unavailable"' in body:
        ok(f"{label}: refused 503 unavailable with Retry-After: 1")
    else: bad(f"{label}: wanted 503 unavailable with Retry-After: 1, got '{st}'")

def cell_D6(port, pid):
    put(port, "/act/conn/drain", b'{"a":"1"}')
    s = partial_head(port, "/act/conn/drain")
    t0 = sigterm(pid); time.sleep(0.5)
    send_tolerant(s, b"1\r\n\r\n")
    refused_stopping("D6 a request whose head completes after SIGTERM", response(s, 5))
    exits("D6 after the refusal", pid, t0, 5)

def cell_F(port, pid):
    """RESTACT_MAX_INFLIGHT=1: a held PUT has the permit and an action waits for it."""
    st, _, _ = request(port, "POST", "/act/drainfx/1:probe", b"set before yes")
    if not st.startswith("http/1.1 200"): bad(f"F the control action failed: {st}"); return
    s, rest = held_put(port, "/act/conn/held")
    q = conn(port); body = b"set queued yes"
    q.sendall(head("/act/drainfx/1:probe", f"Content-Length: {len(body)}\r\n", method="POST", port=port) + body)
    r, _, _ = wait_readable(q, 0.7)
    if r: bad("F the action did not wait for the permit, so the cell proves nothing"); return
    ok("F the action waits while the held PUT has the only permit")
    t0 = sigterm(pid)
    refused_stopping("F the waiting action", response(q, 3))
    send_tolerant(s, rest)
    st, _, _ = response(s, 10)
    ok(f"F the request holding the permit is served ({st})") if st.startswith("http/1.1 2") else bad(f"F the held PUT got '{st}'")
    exits("F after both", pid, t0, 10)

def cell_H(port, pid):
    """The request begins just before the signal and runs to the 2 s request timeout."""
    s = conn(port); s.sendall(head("/act/drainspin:run", "Content-Length: 4\r\n", method="POST", port=port) + b"loop")
    time.sleep(0.2)
    if wait_readable(s, 0)[0]: bad("H the looping action answered before the signal"); return
    t0 = sigterm(pid)
    st, _, _ = response(s, 15)
    ok("H a request that runs to its timeout still receives its 504") if st.startswith("http/1.1 504") else bad(f"H wanted 504, got '{st}' (empty: the connection was cut)")
    exits("H once the verb returns", pid, t0, 20)

def cell_I(port, pid, pport):
    s = partial_head(pport)
    t0 = sigterm(pid)
    exits("I a partial head on the probe listener", pid, t0, 12)

def admin_paused(port, pid, pause, path, label):
    s = conn(port); s.sendall(head(path, "Content-Length: 0\r\n", method="POST", port=port))
    t0 = time.monotonic()
    while not os.path.exists(os.path.join(pause, "reached")):
        if time.monotonic() - t0 > 10: bad(f"{label} {path} never reached the test pause (debug build?)"); return
        time.sleep(0.05)
    sigterm(pid); time.sleep(0.5)
    t0 = sigterm(pid)
    seen, how = read_end(s, 5)
    ok(f"{label} the second SIGTERM closes the caller's connection") if how != "open" and not seen else bad(f"{label} the connection was not closed unanswered ({how}, {seen[:20]!r})")
    time.sleep(1.0)
    ok(f"{label} the host waits for the unfinished {path}") if alive(pid) else bad(f"{label} the host exited with {path} unfinished")
    open(os.path.join(pause, "release"), "w").close()
    exits(f"{label} once it is released", pid, t0, 30)

def cell_G(port, pid, pause, path):
    st = put(port, "/act/drainseed/wiped", b'{"k":"gone"}')
    if not (st or "").startswith("HTTP/1.1 2"): bad(f"G could not create the object: {st}"); return
    admin_paused(port, pid, pause, path, "G")

def cell_J(port, pid):
    """A respond-async action that is still running at the signal: the host exits once it ends."""
    if not mark(port, "J", "2"): return
    # Seconds of work on a fast machine, and well under the verb's 30 s on a slow one.
    loc = start_op(port, "J", "2", b"multi\nsetat drainrun/2 started yes\ncall drainburn:run burn 12000000000\nset async done")
    if not (loc and op_running(port, "J", "2") and op_pending(port, "J", loc)): return
    print(f"OPERATION {loc}", flush=True)
    t0 = sigterm(pid)
    exits("J with an operation running", pid, t0, 60)

def start_op(port, label, obj, body):
    """The Location of a respond-async start on drainfx/OBJ, or None (reported)."""
    st, _, _ = request(port, "POST", f"/act/drainfx/{obj}:probe", body, "Prefer: respond-async\r\n")
    # The id is case-sensitive, so it is read from the head as sent.
    loc = [l.split(":", 1)[1].strip() for l in response.raw_head.split("\r\n") if l.lower().startswith("location:")]
    if st.startswith("http/1.1 202") and loc: return loc[0]
    bad(f"{label} the asynchronous start on drainfx/{obj} failed: {st}")

def mark(port, label, obj):
    st = put(port, f"/act/drainrun/{obj}", b'{"started":"no"}')
    if (st or "").startswith("HTTP/1.1 2"): return True
    bad(f"{label} could not create drainrun/{obj}: {st}")
    return False

def op_running(port, label, obj, bound=60):
    """Wait for what the operation on drainfx/OBJ writes first: `done` is false while it waits to start as well.
    A listing takes no permit, so it answers while the operation holds the only one. The object exists before the
    start (mark), because the host's index of paths can miss one a running worker creates; values are read each time."""
    t0 = time.monotonic(); page = b""
    while time.monotonic() - t0 < bound:
        st, _, page = request(port, "GET", "/act?prefix=drainrun/&filter=started=yes")
        if not st.startswith("http/1.1 200"): bad(f"{label} the listing of drainrun answered {st}"); return False
        if f'"drainrun/{obj}"'.encode() in page: return True
        time.sleep(0.05)
    bad(f"{label} the operation on drainfx/{obj} did not start within {bound} s ({page[:200]!r})")
    return False

def op_pending(port, label, loc):
    st, _, op = request(port, "GET", loc)
    if b'"done":false' in op: return True
    bad(f"{label} an operation had ended before the signal ({st}, {op[:120]!r}), so the cell proves nothing")

def two_ops(port, label):
    """RESTACT_MAX_WASM_INFLIGHT=1: the first operation runs with the only permit, the second has not started."""
    if not mark(port, label, "3"): return False
    first = start_op(port, label, "3", b"multi\nsetat drainrun/3 started yes\ncall drainburn:run burn 12000000000\nset first done")
    if not (first and op_running(port, label, "3")): return False
    second = start_op(port, label, "4", b"set second done")
    return bool(second) and op_pending(port, label, first) and op_pending(port, label, second)

def cell_K(port, pid):
    """An operation that was accepted and waits for a permit at the signal still runs."""
    if not two_ops(port, "K"): return
    t0 = sigterm(pid)
    exits("K with an accepted operation waiting", pid, t0, 60)

def cell_M(port, pid):
    """No start fits the wall-clock ceiling before the deadline: one signal closes out the waiting operation."""
    if not two_ops(port, "M"): return
    t0 = sigterm(pid)
    exits("M with no time left to start", pid, t0, 60)

def cell_L(port, pid, log):
    """A second signal: the waiting operation is not run, the running one completes."""
    if not two_ops(port, "L"): return
    t0 = sigterm(pid)
    # Two signals close together can arrive as one, so the second waits for the line the first one logs.
    while b"waiting to start at the stop" not in open(log, "rb").read():
        if time.monotonic() - t0 > 20: bad("L no line in the log says that the first signal arrived"); return
        time.sleep(0.05)
    if not alive(pid): bad("L the host exited on the first signal with an operation running"); return
    t0 = sigterm(pid)
    exits("L after a second signal", pid, t0, 60)

cmd, args = sys.argv[1], sys.argv[2:]
fn = globals()["cell_" + cmd]
fn(*[int(a) if a.isdigit() else a for a in args])
PY

build_guest component demo || { echo "demo build failed"; exit 2; }
build_guest component obj-probe || { echo "obj-probe build failed"; exit 2; }
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
OBJ_PROBE=examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm

start_host() {  # start_host VAR=value ...  (env for the host; log in $LOG)
  stop_host; test_host_kill_port; test_host_kill_port "$PPORT"
  curl -sf "http://$B/healthz" >/dev/null 2>&1 && { bad "a host already answers on :$PORT"; return 1; }
  [ -z "$DATA" ] || rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-conn.XXXXXX")"
  run_host "$@"
}

run_host() {  # start a host over the current $DATA
  env RESTACT_DATA_DIR="$DATA" "$@" "$BIN" >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 300); do curl -sf "http://$B/healthz" >/dev/null 2>&1 && break; kill -0 "$HOST" 2>/dev/null || break; sleep 0.1; done
  curl -sf "http://$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see log)"; return 1; }
}

# Run a held-cap healthcheck leg: 8 holders fill the cap; the cap is verified full before the exit code counts.
held_healthcheck() {  # held_healthcheck LABEL EXPECT(0|nonzero) -- env for the healthcheck...
  local label="$1" want="$2"; shift 3
  : >"$HOLDOUT"
  python3 "$CELLS" hold "$PORT" 8 >"$HOLDOUT" 2>&1 &
  local hp=$!
  for _ in $(seq 1 100); do grep -q READY "$HOLDOUT" && break; sleep 0.1; done
  if ! grep -q '^FULL$' "$HOLDOUT"; then
    bad "$label — the cap was not full while the healthcheck ran, so the result proves nothing"
    kill "$hp" 2>/dev/null; wait "$hp" 2>/dev/null; return
  fi
  local rc=0
  # shellcheck disable=SC2086  # HC_ARGS is a word list on purpose
  env -u RESTACT_PROBE_BIND "$@" "$BIN" healthcheck $HC_ARGS >/dev/null 2>&1 || rc=$?
  if [ "$want" = 0 ]; then [ "$rc" = 0 ] && ok "$label (exit 0)" || bad "$label — wanted exit 0, got $rc"
  else [ "$rc" != 0 ] && ok "$label (exit $rc)" || bad "$label — wanted a non-zero exit, got 0"; fi
  kill "$hp" 2>/dev/null; wait "$hp" 2>/dev/null
}

boot_a() {
  local label="$1"; shift
  say "[$label] Boot A: cap 8, both deadlines off, probe listener on :$PPORT"
  start_host RESTACT_MAX_CONNECTIONS=8 RESTACT_HEADER_READ_TIMEOUT_MS=off RESTACT_SEND_TIMEOUT_MS=off \
    RESTACT_PROBE_BIND="127.0.0.1:$PPORT" "$@" || return
  SRC="$(mktemp "${TMPDIR:-/tmp}/restact-conn.XXXXXX.ports")"
  local before after
  python3 "$CELLS" A "$PORT" "$PPORT" "$SRC" 2>&1 | { while IFS= read -r l; do
      case "$l" in BURST-START) before="$(grep -c 'connection cap reached' "$LOG")";; BURST-END) after="$(grep -c 'connection cap reached' "$LOG")";; *) echo "$l";; esac
    done; echo "BURST ${before:-unseen} ${after:-unseen}" >"$SRC.burst"; } | relay
  local arc=${PIPESTATUS[0]}
  [ "$arc" -eq 0 ] || bad "cell A exited $arc"
  local lines; lines="$(grep -c 'connection cap reached' "$LOG")"
  [ "$lines" -ge 1 ] && ok "A6 the log has a 'connection cap reached' line ($lines in all)" || bad "A6 no 'connection cap reached' line in the log"
  read -r _ b4 af <"$SRC.burst"
  if [ "$b4" = unseen ] || [ "$af" = unseen ]; then bad "A6 the burst did not run to its end"; af=0; b4=0; fi
  [ "$((af - b4))" -le 3 ] && ok "A6 a burst of 20 refusals logged at most 3 lines ($((af - b4)))" || bad "A6 a burst of 20 refusals logged $((af - b4)) lines (a throttle of one per 10 s allows at most 3)"
  local leaked=0 p
  while read -r p; do
    [ -z "$p" ] && continue
    grep 'connection cap reached' "$LOG" | grep -qE "(^|[^0-9A-Za-z])${p}([^0-9A-Za-z]|\$)" && leaked=$p
  done <"$SRC"
  [ "$leaked" = 0 ] && ok "A6 no 'connection cap reached' line names a client source port" || bad "A6 a refusal line names the client port $leaked"
  rm -f "$SRC" "$SRC.burst"
  grep -qiE 'warning:.*RESTACT_MAX_CONNECTIONS' "$LOG" && ok "A7 boot warns that the cap binds before the in-flight and SSE limits" || bad "A7 no cap-below-limits warning at boot"
  grep -qiE 'warning:.*RESTACT_HEADER_READ_TIMEOUT_MS' "$LOG" && ok "A7 boot warns that the header deadline is off" || bad "A7 no header-deadline off warning at boot"
  grep -qiE 'warning:.*RESTACT_SEND_TIMEOUT_MS' "$LOG" && ok "A7 boot warns that the send deadline is off" || bad "A7 no send-deadline off warning at boot"
  say "[$label] A8/A9: a full cap and the health probes"
  held_healthcheck "A8 healthcheck against the main port fails while the cap is full" nonzero -- RESTACT_BIND="$B"
  held_healthcheck "A9 healthcheck on the probe listener passes while the cap is full" 0 -- RESTACT_BIND="$B" RESTACT_PROBE_BIND="127.0.0.1:$PPORT"
  HC_ARGS=--ready held_healthcheck "A9 healthcheck --ready on the probe listener passes while the cap is full" 0 -- RESTACT_BIND="$B" RESTACT_PROBE_BIND="127.0.0.1:$PPORT"
  cell probe "$PORT" "$PPORT"
}

boot_s() {
  local label="$1"; shift
  say "[$label] Boot S: share of 4 connections per source"
  start_host RESTACT_MAX_CONNECTIONS_PER_SOURCE=4 "$@" || return
  grep -E 'RESTACT_MAX_CONNECTIONS_PER_SOURCE' "$LOG" | grep -qw 4 && ok "S0 the boot line states the share" || bad "S0 no boot line states RESTACT_MAX_CONNECTIONS_PER_SOURCE=4"
  cell S "$PORT"
  grep -E 'warning:.*RESTACT_MAX_CONNECTIONS_PER_SOURCE' "$LOG" | grep -qw 4 && ok "S5 the refusal is logged naming the variable" || bad "S5 no warning names RESTACT_MAX_CONNECTIONS_PER_SOURCE"
  grep -E 'warning:.*RESTACT_MAX_CONNECTIONS_PER_SOURCE' "$LOG" | grep -qE '127\.0\.0\.[12]' && bad "S5 a log line names a source address" || ok "S5 no per-source log line names a source address"
}

boot_b() {
  local label="$1"; shift
  say "[$label] Boot B: cap 64, deadlines 2000 ms, blob limit 40 MiB"
  start_host RESTACT_MAX_CONNECTIONS=64 RESTACT_HEADER_READ_TIMEOUT_MS=2000 RESTACT_SEND_TIMEOUT_MS=2000 \
    RESTACT_MAX_BLOB_BYTES=41943040 "$@" || return
  local c
  for c in B1 B2 B3 B4 B5 B6 B7 B8; do cell "$c" "$PORT"; done
  cell B9 "$PORT" "$DEMO"
  cell B10 "$PORT" "$HOST"
  local waited=0
  while kill -0 "$HOST" 2>/dev/null && [ "$waited" -lt 200 ]; do sleep 0.1; waited=$((waited+1)); done
  if kill -0 "$HOST" 2>/dev/null; then bad "B10 the host did not exit within 20 s of SIGTERM"
  else wait "$HOST"; local rc=$?; [ "$rc" = 0 ] && ok "B10 the host exits 0 after delivering the in-flight request" || bad "B10 the host exited $rc"; fi
  HOST=
}

# The exit status of a host a Boot D cell signalled; one still running is killed (the cell has already failed).
drained_exit() {  # drained_exit LABEL
  local n=0 rc=0
  while kill -0 "$HOST" 2>/dev/null && [ "$n" -lt 50 ]; do sleep 0.1; n=$((n+1)); done
  if kill -0 "$HOST" 2>/dev/null; then
    bad "$1 the host never exited"; kill -9 "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null
  else
    wait "$HOST" || rc=$?
    [ "$rc" = 0 ] && ok "$1 the host exits 0" || bad "$1 the host exited $rc"
  fi
  HOST=
}

deploy() {  # deploy FILE QUERY: an action on the running host
  local c
  c="$(curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/wasm' --data-binary @"$1" "http://$B/act/modules?$2&kind=action")"
  [ "$c" = 201 ] || { bad "deploy $2 answered $c"; return 1; }
}
BIG_BUDGET='fuel=100000000000000'
deploy_probe() { deploy "$OBJ_PROBE" "verb=drainfx/%7Bid%7D:probe&object=allow&calls=drainburn:run&$BIG_BUDGET&wall_ms=30000"; }

holds() {  # holds LABEL PATH WANT: the object's GET body contains WANT
  local got; got="$(curl -gs -w ' [status %{http_code}]' "http://$B$2")"
  grep -qF -- "$3" <<<"$got" && ok "$1" || bad "$1: GET $2 answered ${got:0:300}"
}
absent() {  # absent LABEL PATH: no object is stored there
  local got; got="$(curl -gs -w ' [status %{http_code}]' "http://$B$2")"
  [[ "$got" == *' [status 404]' ]] && ok "$1" || bad "$1: GET $2 answered ${got:0:300}"
}
deploy_burn() { deploy "$DEMO" "verb=drainburn:run&$BIG_BUDGET&wall_ms=30000"; }
unstarted_lines() { grep -c 'accepted asynchronous operation(s) had not started' "$LOG"; }

boot_d() {
  local label="$1"; shift
  # The 2 s request timeout makes the drain deadline 7 s; with the other two deadlines off, only the stop closes anything.
  local short=(RESTACT_REQUEST_TIMEOUT_MS=2000 RESTACT_HEADER_READ_TIMEOUT_MS=off RESTACT_SEND_TIMEOUT_MS=off
    RESTACT_MAX_BLOB_BYTES=41943040)
  say "[$label] Boot D: the bounded stop"
  local c
  for c in D1 D2 D3 D5 D6; do
    start_host "${short[@]}" "$@" || continue
    cell "$c" "$PORT" "$HOST"
    drained_exit "$c"
  done
  # The same refusal with the request cap off, where no permit is waited for.
  if start_host "${short[@]}" RESTACT_MAX_INFLIGHT=0 "$@"; then
    cell D6 "$PORT" "$HOST"
    drained_exit "D6 with the cap off"
  fi
  if start_host RESTACT_HEADER_READ_TIMEOUT_MS=off "$@"; then
    cell D4 "$PORT" "$HOST" "$LOG"
    drained_exit D4
  fi
  if start_host RESTACT_HEADER_READ_TIMEOUT_MS=off RESTACT_PROBE_BIND="127.0.0.1:$PPORT" "${short[0]}" "$@"; then
    cell I "$PORT" "$HOST" "$PPORT"
    drained_exit I
  fi
  if start_host "${short[@]}" "$@" && deploy "$DEMO" "verb=drainspin:run&$BIG_BUDGET&wall_ms=4000"; then
    cell H "$PORT" "$HOST"
    drained_exit H
  fi
  # F: the waiting action is refused, and a restart over the same data shows it never ran.
  if start_host RESTACT_MAX_INFLIGHT=1 "$@" && deploy_probe; then
    cell F "$PORT" "$HOST"
    drained_exit F
    if run_host "$@"; then
      holds "[$label] F control: the action run before the stop took effect" /act/drainfx/1 '"before"'
      curl -gs "http://$B/act/drainfx/1" | grep -qF '"queued"' && bad "[$label] F the refused action ran" || ok "[$label] F the refused action left no effect"
    fi
  fi
  # J: what a running respond-async operation leaves behind. Operations are in memory on this store.
  if start_host RESTACT_MAX_VERB_FUEL=100000000000000 "$@" && deploy_probe && deploy_burn; then
    : >"$HOLDOUT"
    python3 "$CELLS" J "$PORT" "$HOST" >"$HOLDOUT" 2>&1 || bad "cell J exited non-zero"
    local op; op="$(awk '/^OPERATION / {print $2}' "$HOLDOUT")"
    grep -v '^OPERATION ' "$HOLDOUT" | relay
    drained_exit J
    grep -q 'waiting to start at the stop' "$LOG" && bad "J the signal warns about a waiting operation although none waits" || ok "J no warning at the signal when no operation waits"
    if [ -n "$op" ] && run_host "$@"; then
      holds "[$label] J the verb's write is there after the restart" /act/drainfx/2 '"done"'
      local code; code="$(curl -gs -o /dev/null -w '%{http_code}' "http://$B/${op#/}")"
      [ "$code" = 404 ] && ok "[$label] J the operation is gone after the restart" || bad "[$label] J the operation answered $code after the restart"
    fi
  fi
  # K, L: one permit and two accepted operations, so the second has not started at the signal.
  if start_host RESTACT_MAX_WASM_INFLIGHT=1 RESTACT_MAX_VERB_FUEL=100000000000000 "$@" && deploy_probe && deploy_burn; then
    cell K "$PORT" "$HOST"
    drained_exit K
    [ "$(grep -cE '(^|[^0-9])1 accepted asynchronous operation\(s\) waiting to start at the stop; the host can need 65 s or more' "$LOG")" = 1 ] \
      && ok "K one warning at the signal counts the waiting operation and names the wait" || bad "K no single warning at the signal counts the waiting operation"
    [ "$(unstarted_lines)" = 0 ] && ok "K no log line counts an operation that did not run" || bad "K a log line counts an operation that did not run"
    if run_host "$@"; then
      holds "[$label] K the running operation's write is there" /act/drainfx/3 '"done"'
      holds "[$label] K the waiting operation ran before the exit" /act/drainfx/4 '"done"'
    fi
  fi
  if start_host RESTACT_MAX_WASM_INFLIGHT=1 RESTACT_MAX_VERB_FUEL=100000000000000 "$@" && deploy_probe && deploy_burn; then
    cell L "$PORT" "$HOST" "$LOG"
    drained_exit L
    [ "$(unstarted_lines)" = 1 ] && grep -qE '(^|[^0-9])1 accepted asynchronous operation\(s\) had not started' "$LOG" \
      && ok "L one log line counts the operation that did not run" || bad "L wanted one line counting 1 operation, found $(unstarted_lines)"
    if run_host "$@"; then
      holds "[$label] L the running operation completed" /act/drainfx/3 '"done"'
      absent "[$label] L the waiting operation did not run" /act/drainfx/4
    fi
  fi
  # M: the verb wall-clock ceiling is the whole drain deadline (65 s), so nothing starts after the first signal.
  if start_host RESTACT_MAX_WASM_INFLIGHT=1 RESTACT_MAX_VERB_FUEL=100000000000000 RESTACT_MAX_VERB_WALL_MS=65000 "$@" && deploy_probe && deploy_burn; then
    cell M "$PORT" "$HOST"
    drained_exit M
    [ "$(unstarted_lines)" = 1 ] && ok "M one log line for the operation that did not run" || bad "M wanted one line, found $(unstarted_lines)"
    if run_host "$@"; then
      holds "[$label] M the running operation completed" /act/drainfx/3 '"done"'
      absent "[$label] M the waiting operation did not run" /act/drainfx/4
    fi
  fi
  # G: a reset or checkpoint cut off by a second signal still runs to its end.
  [ -z "$AUX" ] || rm -rf "$AUX"
  AUX="$(mktemp -d "${TMPDIR:-/tmp}/restact-conn.XXXXXX")"
  mkdir "$AUX/seeds" "$AUX/reset" "$AUX/checkpoint"
  printf '%s' '{"restact_seed":1,"entries":[{"object":"drainseed/a","members":{"k":"seeded"}}]}' >"$AUX/seeds/restact-seed.json"
  if start_host RESTACT_ADMIN_RESET=public RESTACT_SEED_DIRS="$AUX/seeds" RESTACT_TEST_RESET_PAUSE_DIR="$AUX/reset" "$@"; then
    cell G "$PORT" "$HOST" "$AUX/reset" /admin/reset
    drained_exit "G reset"
    # No seeds on this boot, so only the reset itself can have put the seeded object back.
    if run_host RESTACT_SEED_DIRS= "$@"; then
      holds "[$label] G the reset reapplied the seeds" /act/drainseed/a '"seeded"'
      local code; code="$(curl -gs -o /dev/null -w '%{http_code}' "http://$B/act/drainseed/wiped")"
      [ "$code" = 404 ] && ok "[$label] G the reset wiped the other object" || bad "[$label] G the object the reset wipes answered $code"
    fi
  fi
  if start_host RESTACT_ADMIN_CHECKPOINT=public RESTACT_TEST_CHECKPOINT_PAUSE_DIR="$AUX/checkpoint" "$@"; then
    cell G "$PORT" "$HOST" "$AUX/checkpoint" /admin/checkpoint
    drained_exit "G checkpoint"
    local stamps=("$DATA"/snapshots/*/CHECKPOINT.json)
    [ -f "${stamps[0]}" ] && ok "[$label] G the checkpoint was published whole" || bad "[$label] G no published checkpoint"
  fi
  rm -rf "$AUX"; AUX=
}

# An isolating host also plans fd headroom for its workers, which moves the open-file plan and the cap A1/A6/A7 assert.
for backend in inproc isolation; do
  extra=()
  [ "$backend" = isolation ] && extra=(RESTACT_ISOLATION=process)
  boot_a "$backend" "${extra[@]}"
  boot_b "$backend" "${extra[@]}"
  boot_s "$backend" "${extra[@]}"
  boot_d "$backend" "${extra[@]}"
done

# Each bad value must refuse to start, naming the variable, ending "refusing to start", with the
# escape byte escaped. A host that starts instead is a failure.
refusal() {  # refusal VAR VALUE [ALSO_NAMED_VAR]
  local var="$1" val="$2" also="${3:-}" t0 rc out
  stop_host; test_host_kill_port; test_host_kill_port "$PPORT"
  [ -z "$DATA" ] || rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-conn.XXXXXX")"
  env RESTACT_DATA_DIR="$DATA" "$var=$val" "$BIN" >"$LOG" 2>&1 &
  HOST=$!
  t0=$(mono_s)
  while kill -0 "$HOST" 2>/dev/null; do
    if curl -sf "http://$B/healthz" >/dev/null 2>&1; then bad "$var=$(printf %q "$val") — the host started instead of refusing"; stop_host; return; fi
    [ $(($(mono_s) - t0)) -ge 30 ] && { bad "$var=$(printf %q "$val") — still running after 30 s"; stop_host; return; }
    sleep 0.1
  done
  wait "$HOST"; rc=$?; HOST=
  out="$(cat "$LOG")"
  if [ "$rc" = 0 ]; then bad "$var=$(printf %q "$val") — exited 0"; return; fi
  printf '%s' "$out" | grep -qF "$var" || { bad "$var=$(printf %q "$val") — stderr does not name the variable"; return; }
  [ -z "$also" ] || printf '%s' "$out" | grep -qF "$also" || { bad "$var=$(printf %q "$val") — stderr does not name $also"; return; }
  printf '%s' "$out" | grep -q 'refusing to start' || { bad "$var=$(printf %q "$val") — stderr lacks 'refusing to start'"; return; }
  printf '%s' "$out" | grep -q $'\x1b' && { bad "$var=$(printf %q "$val") — the escape byte appears raw"; return; }
  ok "$var=$(printf %q "$val") is refused at boot (exit $rc)"
}

say "boot refusals (representative smoke checks; Rust unit tests cover every malformed value)"
refusal RESTACT_MAX_CONNECTIONS $'\x1b[31m'
refusal RESTACT_MAX_CONNECTIONS_PER_SOURCE 1025 RESTACT_MAX_CONNECTIONS
for var in RESTACT_HEADER_READ_TIMEOUT_MS RESTACT_SEND_TIMEOUT_MS; do refusal "$var" 999; done
refusal RESTACT_PROBE_BIND "127.0.0.1:$PORT" RESTACT_BIND

say "RESTACT_PROBE_BIND=off starts and the boot line says so"
if start_host RESTACT_PROBE_BIND=off; then
  grep -iE 'probe' "$LOG" | grep -qiw off && ok "the boot line reports the probe listener off" || bad "no boot line reports the probe listener off"
  stop_host
fi

# Open files: only Linux exposes /proc/<pid>/limits.
if [ -r /proc/self/limits ]; then
  say "the open-file limit follows the cap"
  limits_of() { awk '/^Max open files/ {print $4, $5}' "/proc/$1/limits"; }   # soft hard
  [ -z "$DATA" ] || rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-conn.XXXXXX")"
  hard0="$(ulimit -Hn)"
  stop_host; test_host_kill_port
  RESTACT_DATA_DIR="$DATA" bash -c 'ulimit -Sn 256; exec "$0"' "$BIN" >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 300); do curl -sf "http://$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  read -r soft hard <<<"$(limits_of "$HOST")"
  { [ "$soft" = unlimited ] || [ "${soft:-0}" -ge 2048 ] 2>/dev/null; } && ok "soft open-file limit raised from 256 to $soft" || bad "soft open-file limit is $soft, wanted at least 2048"
  [ "$hard" = "$hard0" ] && ok "the hard limit is unchanged ($hard)" || bad "the hard limit changed from $hard0 to $hard"
  grep -qiE 'open.?files?|nofile|RLIMIT' "$LOG" && ok "the boot log has the raise line" || bad "no open-file raise line in the boot log"
  stop_host; test_host_kill_port
  RESTACT_DATA_DIR="$DATA" bash -c 'ulimit -Sn 256; ulimit -Hn 512; exec "$0"' "$BIN" >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 300); do curl -sf "http://$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  read -r soft hard <<<"$(limits_of "$HOST")"
  [ "$soft" = 512 ] && ok "with a hard limit of 512 the soft limit becomes 512" || bad "soft limit is $soft, wanted 512"
  grep -iE 'effective' "$LOG" | grep -q 256 && ok "the boot line reports an effective cap of 256" || bad "no boot line reports an effective cap of 256"
  grep -iE 'warning' "$LOG" | grep 1024 | grep 256 | grep 512 | grep -q EMFILE && ok "the warning names 1024, 256, 512 and says EMFILE can still come first" || bad "no warning naming 1024, 256 and 512 and EMFILE"
  stop_host
else
  skip "open-file cells need /proc (Linux only)"
fi

say "Boot C: cap and both deadlines off, 1100 idle connections"
hard_now="$(ulimit -Hn)"
if [ "$hard_now" != unlimited ] && [ "$hard_now" -lt 4096 ]; then
  skip "Boot C needs a hard open-file limit of at least 4096 (have $hard_now)"
else
  [ -z "$DATA" ] || rm -rf "$DATA"; DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-conn.XXXXXX")"
  stop_host; test_host_kill_port
  RESTACT_DATA_DIR="$DATA" RESTACT_MAX_CONNECTIONS=off RESTACT_HEADER_READ_TIMEOUT_MS=off RESTACT_SEND_TIMEOUT_MS=off \
    bash -c 'ulimit -Sn 4096; exec "$0"' "$BIN" >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 300); do curl -sf "http://$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  l="$(grep -iE 'connections' "$LOG" | while IFS= read -r x; do [ "$(printf '%s' "$x" | grep -oiw off | wc -l)" -ge 3 ] && echo "$x"; done | head -1)"
  [ -n "$l" ] && ok "the boot info line reports off for the cap and both deadlines" || bad "no boot info line reports off three times"
  for var in RESTACT_MAX_CONNECTIONS RESTACT_HEADER_READ_TIMEOUT_MS RESTACT_SEND_TIMEOUT_MS; do
    grep -qiE "warning:.*$var" "$LOG" && ok "boot warns that $var is off" || bad "no off warning for $var"
  done
  grep -qiE 'raise|raising|open.?files' "$LOG" && bad "the open-file limit was raised although the cap is off" || ok "no open-file raise with the cap off"
  cell C "$PORT"
  stop_host
fi

say "Results: $PASS passed, $FAIL failed, $SKIP skipped"
[ "$FAIL" = 0 ] || exit 1
