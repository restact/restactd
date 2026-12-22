#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
. "$(dirname "${BASH_SOURCE[0]}")/lib/run-dir.sh"
# Host allowlist + cross-origin checks + non-loopback bind interlock (ADR-0117;
# restact#324 DNS rebinding, restact#215 part b CSRF).
#
# Asserts, on BOTH executor backends (in-process and RESTACT_ISOLATION=process):
#   (1) a forged Host is refused (403 forbidden); /healthz is exempt; 127.0.0.1 is admitted;
#   (2) a cross-site unsafe request (text/plain POST) is refused and has no side effect,
#       while the same request marked same-origin works;
#   (3) /mcp refuses a forged Host and a foreign Origin, and answers a plain initialize;
#   (4) the #215(b) exploit: a cross-site unsafe request carrying the identity header a
#       cookie-session proxy would forward is refused, same-origin passes.
# A request the host answers without reading its body (a 405, a 404) leaves the connection reusable
# or says `Connection: close` (RFC 9112 9.6), the body arriving after the response head.
# Each backend also asserts a verb's stored source (GET :verb/code, JavaScript, Python and Wasm)
# carries X-Content-Type-Options: nosniff and the strict Content-Security-Policy, as verb output does.
# Then the boot cells (one backend): a non-loopback bind without RESTACT_ALLOWED_HOSTS is
# fatal within 15 s and never listens, and so is one with the list but no authentication
# (restactd#998); with the list and a JWT secret it boots, and with the list and
# RESTACT_ALLOW_UNAUTHENTICATED_BIND it boots with a warning; a bad list entry is fatal;
# a lone `*` boots with a warning. RESTACT_PUBLIC_ORIGIN (restactd#1863) names the origin of an MCP resource uri
# on both backends, widens neither the Host allowlist nor the same-origin set, and a malformed value is fatal at boot.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"

PORT=$RESTACT_TEST_PORT
B=localhost:$PORT
WALL=wall_ms=30000   # incidental: lift the 2 s default verb wall so CPU contention cannot 504 a deploy-and-call (restact#342)
PASS=0; FAIL=0; HOST=; DATA=; run_dir_init transport; LOG="$RUN_DIR/host.log"
JS_RUNNER=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm
PY_RUNNER=examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
code() { local d="$1" w="$2"; shift 2; local c; c="$(curl -gs -o /dev/null -w '%{http_code}' "$@")"; [ "$c" = "$w" ] && ok "$d (HTTP $c)" || bad "$d — wanted $w, got $c"; }
body() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) ok "$d";; *) bad "$d — wanted *$w*, got '$g'";; esac; }
nbody() { local d="$1" w="$2"; shift 2; local g; g="$(curl -gs "$@")"; case "$g" in *"$w"*) bad "$d — '$w' unexpectedly present in '$g'";; *) ok "$d";; esac; }

stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; test_host_kill_port "$PORT"; }
cleanup()   { local rc=$?; stop_host; [ -n "$DATA" ] && rm -rf "$DATA"; run_dir_finish "$rc"; }
trap cleanup EXIT

start_host() {
  stop_host
  [ -n "$DATA" ] && rm -rf "$DATA"
  DATA="$(mktemp -d "${TMPDIR:-/tmp}/restact-transport.XXXXXX")"
  env RESTACT_OBJECT_BINDING=implicit RESTACT_DATA_DIR="$DATA" RESTACT_JS_RUNNER_WASM="$JS_RUNNER" RESTACT_PY_RUNNER_WASM="$PY_RUNNER" "$@" ./target/debug/restactd >"$LOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "$B/healthz" >/dev/null 2>&1 && break; sleep 0.1; done
  curl -sf "$B/healthz" >/dev/null 2>&1 || { bad "host failed to start (see $LOG)"; return 1; }
}

JA='Content-Type: application/json'
MCP_INIT='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}'
mcp() { curl -gs -o /dev/null -w '%{http_code}' -X POST -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' --data "$MCP_INIT" "$@" "$B/mcp"; }
POKE='function invoke(i){ obj.setAt("witness/"+i, "saw", "1"); return "ok"; }'

csrf_matrix() {  # $1 label, $2... extra curl args (identity header etc.)
  local p="$1"; shift
  say "[$p] deploy a side-effecting action"
  code "[$p] deploy tx/{id}:poke" 201 "$@" -X POST -H 'Content-Type: text/javascript' --data-binary "$POKE" "$B/act/modules?verb=tx/%7Bid%7D:poke&kind=action&lang=text/javascript&$WALL"
  say "[$p] cross-site unsafe request: refused, no side effect"
  code "[$p] cross-site text/plain POST -> 403" 403 "$@" -X POST -H 'Origin: http://evil.example' -H 'Sec-Fetch-Site: cross-site' -H 'Content-Type: text/plain' --data 'bad' "$B/act/tx/a:poke"
  code "[$p] the refused POST left no witness" 404 "$@" "$B/act/witness/bad"
  say "[$p] control: the same POST marked same-origin works"
  code "[$p] same-origin POST -> 200" 200 "$@" -X POST -H 'Origin: http://localhost' -H 'Sec-Fetch-Site: same-origin' -H 'Content-Type: text/plain' --data 'good' "$B/act/tx/a:poke"
  code "[$p] the witness exists" 200 "$@" "$B/act/witness/good"
}

# source_headers <desc> <url> [curl args]: the response is served, and carries nosniff and the strict
# Content-Security-Policy. The 200 is asserted first so a renamed route cannot pass vacuously.
source_headers() {
  local d="$1" url="$2"; shift 2
  local out st csp
  out="$(curl -gs -o /dev/null -D - "$@" "$url" | tr -d '\r')"
  st="$(printf '%s\n' "$out" | head -1 | awk '{print $2}')"
  if [ "$st" = 200 ]; then ok "$d is served (HTTP 200)"; else bad "$d — wanted HTTP 200, got '$st'"; return; fi
  if printf '%s\n' "$out" | grep -qi '^x-content-type-options: *nosniff *$'; then ok "$d carries X-Content-Type-Options: nosniff"; else bad "$d — no X-Content-Type-Options: nosniff"; fi
  csp="$(printf '%s\n' "$out" | awk 'tolower(substr($0, 1, index($0, ":") - 1))=="content-security-policy"{sub(/^[^:]*: /, ""); print}')"
  case "$csp" in
    *"default-src 'none'"*"form-action 'none'"*"frame-ancestors 'self'"*) ok "$d carries the strict Content-Security-Policy" ;;
    *) bad "$d — Content-Security-Policy is not the strict one: '$csp'" ;;
  esac
}

# A verb's stored source is client-supplied content on the server's origin (JavaScript, Python and Wasm).
source_matrix() {
  local p="$1"
  say "[$p] verb source (GET :verb/code) is hardened like verb output"
  code "[$p] deploy src:js" 201 -X POST -H 'Content-Type: text/javascript' --data-binary 'function invoke(i){ return "x"; }' "$B/act/modules?verb=src:js&kind=function&lang=text/javascript&$WALL"
  code "[$p] deploy src:py" 201 -X POST -H 'Content-Type: text/x-python' --data-binary 'def invoke(i): return "x"' "$B/act/modules?verb=src:py&kind=function&lang=text/x-python&$WALL"
  code "[$p] deploy src:wasm" 201 -X POST -H 'Content-Type: application/wasm' --data-binary @"$DEMO" "$B/act/modules?verb=src:wasm&kind=function&$WALL"
  source_headers "[$p] JavaScript source" "$B/act/src:js/code"
  source_headers "[$p] JavaScript, executable form (Accept: application/wasm)" "$B/act/src:js/code" -H 'Accept: application/wasm'
  source_headers "[$p] Python source" "$B/act/src:py/code"
  source_headers "[$p] Wasm component" "$B/act/src:wasm/code"
}

# unread_body <desc> <method> <path> <want status>: the body follows the response head, so the host
# has already answered; the connection must then serve a second request or have announced its close.
unread_body() {
  local d="$1" m="$2" path="$3" want="$4" out
  out="$(python3 -I - "$PORT" "$m" "$path" <<'PY'
import socket, sys, time
port, method, path = int(sys.argv[1]), sys.argv[2], sys.argv[3]
body = b'{"a":1}'
s = socket.create_connection(("127.0.0.1", port)); s.settimeout(5)
head = "%s %s HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: %d\r\n\r\n" % (method, path, len(body))
s.sendall(head.encode())
first = b""
while b"\r\n\r\n" not in first:
    chunk = s.recv(65536)
    if not chunk:
        break
    first += chunk
time.sleep(0.1)
status = first.split(b"\r\n")[0].decode(errors="replace")
announced = b"connection: close" in first.lower().split(b"\r\n\r\n")[0]
reusable = False
try:
    s.sendall(body)
    s.sendall(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
    reusable = s.recv(100).startswith(b"HTTP/1.1 200")
except OSError:
    pass
print(status.split(" ")[1] if " " in status else status, "reusable" if reusable else ("announced" if announced else "dropped"))
PY
)"
  case "$out" in
    "$want reusable"|"$want announced") ok "$d (HTTP ${out%% *}, connection ${out##* })" ;;
    "$want dropped") bad "$d: the connection was dropped after the response without Connection: close" ;;
    *) bad "$d: wanted HTTP $want, got '$out'" ;;
  esac
}

# preflight <declared body bytes> [Host]: prints the response head of a CORS preflight (or, with a forged
# Host, a plain POST) that declares that many body bytes (never sent), lower-cased.
preflight() {
  python3 -I - "$PORT" "$1" "${2:-localhost}" <<'PY'
import socket, sys
port, n, host = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
s = socket.create_connection(("127.0.0.1", port)); s.settimeout(5)
if host == "localhost":
    h = "OPTIONS /act/x HTTP/1.1\r\nHost: localhost\r\nOrigin: http://a.example\r\nAccess-Control-Request-Method: PUT\r\n"
else:  # a forged Host is refused by the guard inside CORS, so it is a plain request
    h = "POST /act/x:act HTTP/1.1\r\nHost: %s\r\nContent-Type: application/json\r\n" % host
if n:
    h += "Content-Length: %d\r\n" % n
s.sendall((h + "\r\n").encode())
buf = b""
while b"\r\n\r\n" not in buf:
    c = s.recv(65536)
    if not c:
        break
    buf += c
print(buf.split(b"\r\n\r\n")[0].decode(errors="replace").lower())
PY
}

matrix() {
  local p="$1"
  say "[$p] Host guard"
  code "[$p] forged Host -> 403" 403 -H 'Host: evil.example' "$B/act"
  body "[$p] refusal is forbidden problem+json" '"restact_code":"forbidden"' -H 'Host: evil.example' "$B/act"
  nbody "[$p] refusal does not echo the Host" 'evil.example' -H 'Host: evil.example' "$B/act"
  code "[$p] /healthz exempt for a forged Host" 200 -H 'Host: evil.example' "$B/healthz"
  code "[$p] Host 127.0.0.1:1 admitted" 200 -H 'Host: 127.0.0.1:1' "$B/act"
  say "[$p] a request answered without reading its body keeps the connection honest"
  unread_body "[$p] PUT to a schedule item (405)" PUT /act/schedules/abc 405
  unread_body "[$p] PATCH to a subscription item (405)" PATCH /act/subscriptions/abc 405
  unread_body "[$p] POST to an unrouted path (404)" POST /nonexistent/x 404
  csrf_matrix "$p"
  source_matrix "$p"
}

# preflight_host <desc> <status> <Host> <path>: the status of a CORS preflight sent with that Host, and whether CORS
# answered it (a refused one carries the guard's answer, with no preflight fields).
preflight_host() {
  local d="$1" want="$2" host="$3" path="$4" out st methods=no
  out="$(curl -gs -o /dev/null -D - -X OPTIONS -H 'Origin: http://a.example' -H 'Access-Control-Request-Method: PUT' -H "Host: $host" "$B$path" | tr -d '\r')"
  st="$(printf '%s\n' "$out" | head -1 | awk '{print $2}')"
  printf '%s\n' "$out" | grep -qi '^access-control-allow-methods:' && methods=yes
  local answered=no; [ "$want" = 200 ] && answered=yes
  if [ "$st" = "$want" ] && [ "$methods" = "$answered" ]; then ok "$d (HTTP $st)"; else bad "$d — wanted $want, answered by CORS: $answered; got $st, $methods"; fi
}
preflight_host_matrix() {
  local p="$1"
  say "[$p] CORS preflight under the Host guard"
  preflight_host "[$p] preflight, forged Host -> 403" 403 evil.example /act
  preflight_host "[$p] preflight, forged Host, missing path -> 403" 403 evil.example /act/no/such/object
  preflight_host "[$p] preflight, forged Host, /mcp -> 403" 403 evil.example /mcp
  preflight_host "[$p] preflight, malformed Host -> 400" 400 a@evil.example /act
  preflight_host "[$p] preflight, allowed Host -> 200" 200 localhost /act
}

say "Build host"
cargo build -p restactd >/dev/null 2>&1 || { echo "host build failed"; exit 2; }
[ -f "$JS_RUNNER" ] || { [ "${RESTACT_REQUIRE_JS:-0}" = 1 ] && { echo "RESTACT_REQUIRE_JS=1 but the JS runner is unavailable ($JS_RUNNER)"; exit 2; }; echo "skip: JS runner not built (scripts/build-js-runner.sh)"; exit 0; }
[ -f "$PY_RUNNER" ] || { [ "${RESTACT_REQUIRE_PY:-0}" = 1 ] && { echo "RESTACT_REQUIRE_PY=1 but the Python runner is unavailable ($PY_RUNNER)"; exit 2; }; echo "skip: Python runner not built (scripts/build-py-runner.sh)"; exit 0; }
build_guest component demo || { echo "demo build failed"; exit 2; }

# The Host, CORS, preflight and /mcp cells are parent middleware and run in-process only; the matrix (its CSRF cells
# invoke a JS action that writes, and its witness check reads that write) and the identity-header case run on both backends.
say "In-process backend"
start_host || exit 1
matrix inproc
stop_host

say "Process-isolation backend"
start_host RESTACT_ISOLATION=process || exit 1
matrix isolation
stop_host

say "[inproc] a CORS preflight that declares a body announces the close"
start_host RESTACT_CORS_ALLOW_ORIGIN=http://a.example || exit 1
h="$(preflight 7)"
case "$h" in *"connection: close"*) ok "[inproc] preflight with a 7-byte body carries Connection: close" ;; *) bad "[inproc] preflight with a body lacks Connection: close: $h" ;; esac
h="$(preflight 0)"
case "$h" in *"access-control-allow-origin"*) ok "[inproc] the control preflight is answered by CORS" ;; *) bad "[inproc] the control preflight was not answered by CORS: $h" ;; esac
case "$h" in *"connection: close"*) bad "[inproc] a bodiless preflight carries Connection: close" ;; *) ok "[inproc] a bodiless preflight keeps its connection" ;; esac
h="$(preflight 7 evil.example)"
case "$h" in "http/1.1 403"*"connection: close"*) ok "[inproc] a forged Host with a 7-byte body is refused 403 and announces the close" ;; *) bad "[inproc] forged Host with a body: wanted 403 + Connection: close, got: $h" ;; esac
stop_host

start_host RESTACT_MCP=1 RESTACT_CORS_ALLOW_ORIGIN=http://a.example || exit 1
preflight_host_matrix inproc
stop_host
start_host RESTACT_MCP=1 RESTACT_CORS_ALLOW_ORIGIN=http://a.example RESTACT_ISOLATION=process || exit 1
preflight_host_matrix isolation
stop_host

say "[inproc] /mcp (RESTACT_MCP=1)"
start_host RESTACT_MCP=1 || exit 1
[ "$(mcp -H 'Host: evil.example')" = 403 ] && ok "[inproc] /mcp forged Host -> 403" || bad "[inproc] /mcp forged Host not 403"
[ "$(mcp -H 'Origin: http://evil.example')" = 403 ] && ok "[inproc] /mcp foreign Origin -> 403" || bad "[inproc] /mcp foreign Origin not 403"
[ "$(mcp)" = 200 ] && ok "[inproc] /mcp plain initialize -> 200" || bad "[inproc] /mcp plain initialize not 200"
stop_host

# RESTACT_PUBLIC_ORIGIN (restactd#1863): the origin the MCP facet writes into a resource uri. It is a label: it names
# no Host the server answers to and is not same-origin. The facet runs in the parent, so both backends are asserted.
PUBO=https://api.example.com
BLOBF="${RUN_DIR:?}/blob.bin"; printf '\211\000\377\376\200\303' >"$BLOBF"
mcp_uri() {  # prints the uri of the blob resource get_object returns for files/raw; extra curl args follow
  curl -gs -X POST -H "$JA" -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2025-11-25' \
    --data '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_object","arguments":{"path":"files/raw"}}}' "$@" "$B/mcp" \
    | python3 -I -c 'import sys, json; print(json.load(sys.stdin)["result"]["content"][0]["resource"]["uri"])' 2>/dev/null
}
public_origin_matrix() {
  local p="$1" u
  code "[$p] blob PUT files/raw" 201 -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$BLOBF" "$B/act/files/raw"
  u="$(mcp_uri)"
  [ "$u" = "$PUBO/act/files/raw" ] && ok "[$p] get_object resource uri names the public origin, not the request Host" || bad "[$p] resource uri: wanted $PUBO/act/files/raw, got '$u'"
  u="$(mcp_uri -H 'X-Forwarded-Host: evil.example' -H 'X-Forwarded-Proto: http' -H 'Forwarded: host=evil.example')"
  [ "$u" = "$PUBO/act/files/raw" ] && ok "[$p] forwarding fields do not steer the uri" || bad "[$p] forwarded fields changed the uri: '$u'"
  code "[$p] Host: api.example.com is still refused on the data plane (allowlist not widened)" 403 -H 'Host: api.example.com' "$B/act"
  code "[$p] Host: api.example.com is still refused on /mcp" 403 -X POST -H "$JA" -H 'Host: api.example.com' --data "$MCP_INIT" "$B/mcp"
  [ "$(mcp -H "Origin: $PUBO")" = 403 ] && ok "[$p] /mcp from the public origin is cross-origin without a CORS entry" || bad "[$p] /mcp from the public origin was not refused"
  code "[$p] an unsafe data-plane write from the public origin is refused" 403 -X PUT -H "Origin: $PUBO" -H 'Content-Type: text/plain' --data v "$B/act/x/y"
  code "[$p] control: the same /mcp call without an Origin" 200 -X POST -H "$JA" -H 'Accept: application/json, text/event-stream' --data "$MCP_INIT" "$B/mcp"
}

say "[inproc] RESTACT_PUBLIC_ORIGIN"
start_host RESTACT_MCP=1 RESTACT_PUBLIC_ORIGIN="$PUBO" || exit 1
public_origin_matrix inproc
stop_host
say "[isolation] RESTACT_PUBLIC_ORIGIN"
start_host RESTACT_MCP=1 RESTACT_PUBLIC_ORIGIN="$PUBO" RESTACT_ISOLATION=process || exit 1
public_origin_matrix isolation
stop_host
say "[inproc] RESTACT_PUBLIC_ORIGIN listed in RESTACT_CORS_ALLOW_ORIGIN"
start_host RESTACT_MCP=1 RESTACT_PUBLIC_ORIGIN="$PUBO" RESTACT_CORS_ALLOW_ORIGIN="$PUBO" || exit 1
[ "$(mcp -H "Origin: $PUBO")" = 200 ] && ok "[inproc] /mcp from the listed public origin -> 200" || bad "[inproc] /mcp from the listed public origin not 200"
stop_host
say "[inproc] RESTACT_PUBLIC_ORIGIN unset keeps http:// and the request Host"
start_host RESTACT_MCP=1 || exit 1
code "[inproc] blob PUT files/raw" 201 -X PUT -H 'Content-Type: application/octet-stream' --data-binary @"$BLOBF" "$B/act/files/raw"
u="$(mcp_uri)"
[ "$u" = "http://$B/act/files/raw" ] && ok "[inproc] unset: uri is http:// + Host" || bad "[inproc] unset uri: wanted http://$B/act/files/raw, got '$u'"
stop_host

say "[inproc] trusted identity header (the #215(b) cookie-session-proxy exploit)"
start_host RESTACT_TRUSTED_IDENTITY_HEADER=X-User || exit 1
csrf_matrix "inproc+X-User" -H 'X-User: alice'
stop_host

say "[isolation] trusted identity header (the #215(b) cookie-session-proxy exploit)"
start_host RESTACT_TRUSTED_IDENTITY_HEADER=X-User RESTACT_ISOLATION=process || exit 1
csrf_matrix "isolation+X-User" -H 'X-User: alice'
stop_host

# ---- boot cells ---------------------------------------------------------------------------------
boot_fail() {  # $1 desc, $2 stderr needle, env assignments...
  local d="$1" needle="$2"; shift 2
  local out; out="$(mktemp "${TMPDIR:-/tmp}/restact-transport-boot.XXXXXX")"
  env -u RESTACT_ALLOWED_HOSTS -u RESTACT_CORS_ALLOW_ORIGIN -u RESTACT_JWT_SECRET -u RESTACT_OIDC_ISSUER \
    -u RESTACT_TRUSTED_IDENTITY_HEADER -u RESTACT_ALLOW_UNAUTHENTICATED_BIND RESTACT_JS_RUNNER_WASM="$JS_RUNNER" "$@" ./target/debug/restactd >"$out" 2>&1 &
  local pid=$!
  if ! test_host_wait_exit "$pid" 60 test_host_port_in_use "$PORT"; then
    test_host_kill_port "$PORT"
    if [ "$TEST_HOST_SERVED" = 1 ]; then bad "$d — listened on :$PORT"; else bad "$d — $(test_host_not_refused "$out")"; fi
    rm -f "$out"; return
  fi
  local rc=$TEST_HOST_EXIT
  [ "$rc" != 0 ] && ok "$d — exited $rc" || bad "$d — exited 0"
  grep -q -- "$needle" "$out" && ok "$d — stderr names $needle" || bad "$d — stderr lacks $needle: $(tail -3 "$out")"
  ok "$d — never listened"
  rm -f "$out"
}

say "Boot cells"
boot_fail "non-loopback bind without RESTACT_ALLOWED_HOSTS" RESTACT_ALLOWED_HOSTS RESTACT_BIND=0.0.0.0:$PORT
boot_fail "non-loopback bind with no authentication" RESTACT_ALLOW_UNAUTHENTICATED_BIND RESTACT_BIND=0.0.0.0:$PORT RESTACT_ALLOWED_HOSTS=localhost
boot_fail "port in an allowlist entry" 'a.example:443' RESTACT_BIND=127.0.0.1:$PORT RESTACT_ALLOWED_HOSTS='a.example:443'

for v in 'https://api.example.com/mcp' 'https://api.example.com/' 'https://api.example.com?x=1' 'https://api.example.com#f' 'https://u@api.example.com' \
         'https://api.example.com:443' 'http://api.example.com:80' 'ftp://api.example.com' '' 'api.example.com' 'HTTPS://api.example.com' 'https://api.example.com:0'; do
  boot_fail "RESTACT_PUBLIC_ORIGIN='$v'" RESTACT_PUBLIC_ORIGIN RESTACT_BIND=127.0.0.1:$PORT RESTACT_PUBLIC_ORIGIN="$v"
done

start_host RESTACT_BIND=0.0.0.0:$PORT RESTACT_ALLOWED_HOSTS=localhost RESTACT_JWT_SECRET=transport-test-secret-padding-to-32-bytes && {
  code "non-loopback bind with a list boots; localhost -> 200" 200 "$B/act"
  code "...and another Host -> 403" 403 -H 'Host: other.example' "$B/act"
}
stop_host

start_host RESTACT_BIND=0.0.0.0:$PORT RESTACT_ALLOWED_HOSTS=localhost RESTACT_ALLOW_UNAUTHENTICATED_BIND=1 && {
  code "non-loopback bind with no authentication and the opt-out boots; localhost -> 200" 200 "$B/act"
  grep -q 'RESTACT_ALLOW_UNAUTHENTICATED_BIND is set and no authentication is configured' "$LOG" \
    && ok "...and warns at boot" || bad "...and warns at boot: $(tail -3 "$LOG")"
}
stop_host

start_host RESTACT_ALLOWED_HOSTS='*' && {
  grep -q 'warning:.*\*\|warning:.*RESTACT_ALLOWED_HOSTS' "$LOG" && ok "RESTACT_ALLOWED_HOSTS=* warns at boot" || bad "no warning: line for * in $LOG"
  code "* admits a forged Host" 200 -H 'Host: evil.example' "$B/act"
}
stop_host

say "Results: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || exit 1
