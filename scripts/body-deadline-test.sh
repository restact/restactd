#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# Request-body transfer deadline (restact#215 part a).
#
# The outer request timeout (RESTACT_REQUEST_TIMEOUT_MS) deliberately EXEMPTS the SSE-subscribe
# shape (a bare-object `GET /act/<obj>` with `Accept: text/event-stream`), but `handle_act` still
# buffers the request body for that shape. A client that declares a large Content-Length and
# trickles bytes therefore holds a global concurrency permit (RESTACT_MAX_INFLIGHT) for as long
# as it likes; enough of them stall the host. This suite starts its own host with a short timeout
# and asserts:
#   (1) a trickled body on the SSE-subscribe-shaped GET is cut at the deadline;
#   (2) a trickled body on an ordinary POST is cut at the deadline (control: bounded today);
#   (3) with RESTACT_MAX_INFLIGHT=2, two trickling SSE-shaped requests really do hold both permits
#       (a /healthz probe queues: the intercept fired), and once the deadline cuts them the
#       permits are returned and /healthz answers;
#   (3b) the OUTER request deadline: a verb still running when RESTACT_REQUEST_TIMEOUT_MS passes
#       (its own wall limit is far longer) is ended with 504 `timeout`, not 408, which is only for a
#       body still arriving (the two cuts above);
#   (4) a real, BODYLESS SSE subscribe is still exempt: it outlives the deadline (the fix must
#       bound body transfer, not the stream);
# on both executor backends.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

B=localhost:$RESTACT_TEST_PORT
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm
TMO_MS=2000                 # RESTACT_REQUEST_TIMEOUT_MS under test
CUT_MAX=$((TMO_MS/1000 + 8))  # seconds: generous bound on a cut (load-tolerant)
PASS=0; FAIL=0; HOST=; DATA=; LOG="$(mktemp "${TMPDIR:-/tmp}/restact-body-deadline.XXXXXX.log")"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup()   { stop_host; test_host_kill_port; [ -z "$DATA" ] || rm -rf "$DATA"; }
trap cleanup EXIT

command -v python3 >/dev/null 2>&1 || { echo "FAIL: python3 is needed for the raw-socket client"; exit 1; }

start_host() {
  stop_host
  test_host_kill_port
  curl -sf "$B/healthz" >/dev/null 2>&1 && { bad "a host already answers on :$RESTACT_TEST_PORT"; return 1; }
  [ -z "$DATA" ] || rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-body-deadline.XXXXXX")"
  env RESTACT_REQUEST_TIMEOUT_MS="$TMO_MS" RESTACT_DATA_DIR="$DATA" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 300); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

# probe.py METHOD PATH ACCEPT BODY_MODE MAX_WAIT
#   BODY_MODE trickle : declare Content-Length 1000000, send 1 byte every 0.25 s
#             none    : no body at all
# Prints one line: `CUT <secs> <first line of response or EOF>` when the server answered or closed
# the connection within MAX_WAIT, else `OPEN <secs> <first bytes seen>`.
PROBE="$(mktemp "${TMPDIR:-/tmp}/probe.XXXXXX.py")"
cat >"$PROBE" <<'PY'
import select, socket, sys, time
method, path, accept, mode, max_wait = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4], float(sys.argv[5])
host, port = sys.argv[6], int(sys.argv[7])
s = socket.create_connection((host, port))
h = f"{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: {accept}\r\nConnection: keep-alive\r\n"
if mode == "trickle":
    h += "Content-Type: text/plain\r\nContent-Length: 1000000\r\n"
s.sendall((h + "\r\n").encode())
t0 = time.monotonic(); seen = b""
while time.monotonic() - t0 < max_wait:
    r, _, _ = select.select([s], [], [], 0.25)
    if r:
        try:
            d = s.recv(4096)
        except OSError:
            d = b""
        if d == b"":
            print(f"CUT {time.monotonic()-t0:.1f} EOF {seen[:40]!r}"); sys.exit(0)
        seen += d
        if mode == "trickle" or b"\r\n\r\n" not in seen:
            # a response while the body is still incomplete is the server giving up on us
            if mode == "trickle":
                closing = int(b"connection: close" in seen.lower().split(b"\r\n\r\n")[0])
                print(f"CUT {time.monotonic()-t0:.1f} {seen.split(chr(13).encode())[0][:60]!r} close={closing}"); sys.exit(0)
        continue
    if mode == "trickle":
        try:
            s.sendall(b"x")
        except OSError:
            print(f"CUT {time.monotonic()-t0:.1f} EPIPE"); sys.exit(0)
print(f"OPEN {time.monotonic()-t0:.1f} {seen[:80]!r}")
PY
PERMITS="$(mktemp "${TMPDIR:-/tmp}/permits.XXXXXX.py")"
trap '[ "$FAIL" -gt 0 ] && { echo "--- host log (tail) ---"; grep -niE "fail|error|panic" "$LOG" | tail -40; tail -20 "$LOG"; }; rm -f "$PROBE" "$PERMITS" "$LOG"; cleanup' EXIT
cat >"$PERMITS" <<'PY'
import select, socket, sys, time
port, n, tmo = int(sys.argv[1]), int(sys.argv[2]), float(sys.argv[3])
def hdr(path, accept, body):
    h = f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: {accept}\r\n"
    if body: h += "Content-Type: text/plain\r\nContent-Length: 1000000\r\nExpect: 100-continue\r\n"
    return (h + "\r\n").encode()
socks, t_send, cont, cut, buf = [], [], {}, {}, {}
for i in range(n):
    s = socket.create_connection(("127.0.0.1", port)); t_send.append(time.monotonic())
    s.sendall(hdr("/act/bd-obj", "text/event-stream", True)); socks.append(s); buf[s] = b""
t0 = min(t_send); h = None; t_h = None; t_hsend = None; status = {}
last_trickle = time.monotonic()
while time.monotonic() - t0 < 30:
    live = [s for s in socks if s not in cut] + ([h] if h is not None and t_h is None else [])
    if not live: break
    r, _, _ = select.select(live, [], [], 0.05)
    now = time.monotonic()
    for s in r:
        d = s.recv(65536)
        if s is h:
            t_h = now; status["healthz"] = d.split(b"\r\n")[0] if d else b"EOF"; continue
        buf[s] += d
        if not d: cut[s] = now; status.setdefault(socks.index(s), b"EOF"); continue
        while buf[s].startswith(b"HTTP/1.1 100 Continue\r\n\r\n"):
            buf[s] = buf[s][len(b"HTTP/1.1 100 Continue\r\n\r\n"):]; cont[s] = now
        if buf[s].startswith(b"HTTP/1.1 "):
            cut[s] = now; status[socks.index(s)] = buf[s].split(b"\r\n")[0]
    if h is None and len(cont) == n:
        h = socket.create_connection(("127.0.0.1", port)); t_hsend = time.monotonic(); h.sendall(hdr("/healthz", "*/*", False))
    if now - last_trickle >= 0.25:
        last_trickle = now
        for s in socks:
            if s in cont and s not in cut:
                try: s.sendall(b"x")
                except OSError: cut[s] = now
rel = lambda t: None if t is None else round(t - t0, 3)
print("100-continue at:", [rel(cont.get(s)) for s in socks])
print("status:", {k: v for k, v in status.items()}, "healthz answered at:", rel(t_h))
ok = (len(cont) == n and t_h is not None
      and all(status.get(i, b"").startswith(b"HTTP/1.1 4") for i in range(n))
      and status.get("healthz", b"").startswith(b"HTTP/1.1 200")
      and (t_h - t0) >= tmo - 0.01)
print("VERDICT", "PASS" if ok else "FAIL")
PY
build_guest component demo || { echo "demo build failed"; exit 2; }
probe() { python3 "$PROBE" "$1" "$2" "$3" "$4" "$5" 127.0.0.1 "$RESTACT_TEST_PORT"; }

assert_cut() { # desc, probe output [, required status]
  local d="$1" out="$2" want="${3:-}" kind secs
  if [ -n "$want" ] && ! printf '%s' "$out" | grep -q "HTTP/1.1 $want"; then bad "$d — wanted status $want, got: $out"; return; fi
  kind="${out%% *}"; secs="$(printf '%s' "$out" | awk '{print $2}')"
  if [ "$kind" = CUT ] && awk -v s="$secs" -v m="$CUT_MAX" 'BEGIN{exit !(s<=m)}'; then ok "$d ($out)"; else bad "$d — wanted CUT within ${CUT_MAX}s, got: $out"; fi
}

matrix() {
  local label="$1"; shift
  say "[$label] trickled body is cut at the deadline (RESTACT_REQUEST_TIMEOUT_MS=$TMO_MS)"
  start_host "$@" || return
  out="$(probe GET /act/bd-obj 'text/event-stream' trickle 14)"
  assert_cut "SSE-subscribe-shaped GET with a trickled body" "$out" 408
  case "$out" in *close=1) ok "the SSE-shaped 408 announces Connection: close" ;; *) bad "the SSE-shaped 408 lacks Connection: close: $out" ;; esac
  out="$(probe POST /act/bd-obj:act '*/*' trickle 14)"
  assert_cut "ordinary POST action with a trickled body" "$out" 408
  case "$out" in *close=1) ok "the ordinary 408 announces Connection: close" ;; *) bad "the ordinary 408 lacks Connection: close: $out" ;; esac

  say "[$label] a verb that outlives the outer request deadline answers 504, not 408"
  # The verb's own wall (8 s) and fuel are far beyond the 2 s request deadline, so only the outer
  # deadline can end the call; the deploy asserts the intercept is real rather than a vacuous 504.
  dc="$(curl -gs -o /dev/null -w '%{http_code}' -X POST --data-binary @"$DEMO" "$B/act/modules?verb=bd:spin&kind=action&fuel=100000000000000&wall_ms=8000")"
  [ "$dc" = 201 ] && ok "deploy the long-running verb (HTTP $dc)" || bad "deploy the long-running verb — wanted 201, got $dc"
  hdrs="$(curl -gsi -m 7 -X POST --data-binary 'loop' "$B/act/bd:spin")"
  case "$(printf '%s' "$hdrs" | head -1)" in
    *" 504"*) ok "outer deadline -> 504" ;;
    *) bad "outer deadline — wanted 504, got: $(printf '%s' "$hdrs" | head -1)" ;;
  esac
  printf '%s' "$hdrs" | grep -q 'request exceeded the deadline' && ok "the 504 names the request deadline, not the verb wall" || bad "the 504 detail is not the request deadline: $(printf '%s' "$hdrs" | tail -1 | cut -c1-200)"
  printf '%s' "$hdrs" | grep -qi '^retry-after:' && bad "the 504 carries Retry-After" || ok "the 504 carries no Retry-After"
  printf '%s' "$hdrs" | grep -q '"restact_code": *"timeout"' && ok "the 504 carries restact_code timeout" || bad "the 504 lacks restact_code timeout: $(printf '%s' "$hdrs" | tail -1 | cut -c1-200)"

  say "[$label] a bodyless SSE subscribe is still exempt from the deadline"
  # The stream needs an existing object (a missing one answers 404, which would make this control vacuous).
  curl -s -o /dev/null -X PUT -H 'Content-Type: application/json' -d '{"a":"1"}' "$B/act/bd-obj"
  out="$(probe GET /act/bd-obj 'text/event-stream' none 5)"
  case "$out" in
    OPEN*"HTTP/1.1 200"*) ok "bodyless SSE subscribe outlives ${TMO_MS}ms ($out)" ;;
    *) bad "bodyless SSE subscribe should stay open past the deadline with a 200 stream — got: $out" ;;
  esac

  say "[$label] trickling SSE-shaped requests hold global permits only until the deadline"
  start_host RESTACT_MAX_INFLIGHT=2 "$@" || return
  curl -s -o /dev/null -X PUT -H 'Content-Type: application/json' -d '{"a":"1"}' "$B/act/bd-obj"
  # Deterministic: each trickler sends Expect: 100-continue and is inside the handler (holding a
  # permit) once it has seen "100 Continue"; only then is /healthz sent. It must be answered
  # (permits returned) and must not be answered before the deadline could have cut a trickler.
  out="$(python3 "$PERMITS" "$RESTACT_TEST_PORT" 2 "$(awk -v t="$TMO_MS" 'BEGIN{print t/1000}')")"
  if printf '%s\n' "$out" | grep -q '^VERDICT PASS'; then ok "both permits held until the deadline, then /healthz answers ($(printf '%s' "$out" | tr '\n' ' '))"; else bad "permit hold/release: $out"; fi
}

matrix inproc
matrix isolation RESTACT_ISOLATION=process

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
