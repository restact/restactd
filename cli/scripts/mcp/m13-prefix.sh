#!/usr/bin/env bash
# M13 — a base URL with a path prefix. The bridge is given `http://127.0.0.1:<port>/restact` and a
# strip-prefix reverse proxy in front of a real restactd answers only under that prefix: discovery,
# a tool call and a resource read all have to work through it, and every request must reach the
# proxy under the prefix (the proxy answers anything else 404 and logs it as a MISS).
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner
command -v python3 >/dev/null 2>&1 || { echo "python3 not found"; exit 2; }

PROXY_PORT="${PROXY_PORT:-$((RESTACT_TEST_PORT + 1))}"
PREFIX=/restact
PBASE="http://127.0.0.1:$PROXY_PORT$PREFIX"

test_host_kill_port
test_host_preflight
if test_host_port_in_use "$PROXY_PORT"; then
  echo "port $PROXY_PORT (the proxy's) is in use; set PROXY_PORT"
  exit 2
fi

SHOUT_JS='function invoke(input) {
  var body = {};
  try { body = JSON.parse(input || "{}"); } catch (e) { body = {}; }
  return { shout: (((body && body.name) || "world") + "!").toUpperCase() };
}'

PROXY_DIR=""
PROXY_PID=""

# A strip-prefix proxy: `<prefix>/x` is forwarded as `/x`; anything else is a 404 and a MISS line.
start_proxy() {
  PROXY_DIR=$(mktemp -d "${TMPDIR:-/tmp}/m13-prefix.XXXXXX")
  cat >"$PROXY_DIR/proxy.py" <<'PY'
import http.client, json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

listen, upstream, prefix, log = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]
HOP = {"connection", "keep-alive", "transfer-encoding", "te", "trailer", "upgrade", "proxy-authorization", "proxy-authenticate", "host", "content-length"}

class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"
    def note(self, tag):
        with open(log, "a") as f:
            f.write(f"{tag} {self.command} {self.path}\n")
    def handle_any(self):
        if not (self.path == prefix or self.path.startswith(prefix + "/") or self.path.startswith(prefix + "?")):
            self.note("MISS")
            self.send_response(404)
            self.send_header("content-length", "0")
            self.end_headers()
            return
        self.note("HIT")
        n = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(n) if n else None
        conn = http.client.HTTPConnection("127.0.0.1", upstream, timeout=30)
        hdrs = {k: v for k, v in self.headers.items() if k.lower() not in HOP}
        conn.request(self.command, self.path[len(prefix):] or "/", body=body, headers=hdrs)
        r = conn.getresponse()
        data = r.read()
        # restactd writes root-relative references; a server mounted under a prefix writes them with it.
        if self.path.startswith(prefix + "/.well-known/restact") and r.status == 200:
            doc = json.loads(data)
            ref = doc.get("service", {}).get("openapi")
            if isinstance(ref, str) and ref.startswith("/"):
                doc["service"]["openapi"] = prefix + ref
            data = json.dumps(doc).encode()
        self.send_response(r.status)
        for k, v in r.getheaders():
            if k.lower() in HOP:
                continue
            if k.lower() == "location" and v.startswith("/"):
                v = prefix + v
            self.send_header(k, v)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    do_GET = do_POST = do_PUT = do_DELETE = do_PATCH = do_OPTIONS = do_HEAD = handle_any
    def log_message(self, *a):
        pass

ThreadingHTTPServer(("127.0.0.1", listen), H).serve_forever()
PY
  : >"$PROXY_DIR/hits.log"
  python3 "$PROXY_DIR/proxy.py" "$PROXY_PORT" "$RESTACT_TEST_PORT" "$PREFIX" "$PROXY_DIR/hits.log" >"$PROXY_DIR/proxy.out" 2>&1 &
  PROXY_PID=$!
  for _ in $(seq 1 50); do
    curl -fsS "$PBASE/healthz" >/dev/null 2>&1 && return 0
    sleep 0.1
  done
  echo "proxy failed to start:"; cat "$PROXY_DIR/proxy.out"
  return 1
}

stop_proxy() {
  [ -n "$PROXY_PID" ] && kill "$PROXY_PID" 2>/dev/null
  [ -n "$PROXY_PID" ] && wait "$PROXY_PID" 2>/dev/null
  PROXY_PID=""
  [ -n "$PROXY_DIR" ] && rm -rf "$PROXY_DIR"
  PROXY_DIR=""
}
trap 'mcp_stop; stop_host; stop_proxy' EXIT

hit() { grep -qxF "HIT $1" "$PROXY_DIR/hits.log"; }

run_prefix_round() {
  say "M13 — base URL with a path prefix ($PREFIX): discovery, a tool call and a resource read through a strip-prefix proxy"

  start_host || exit 1
  start_proxy || exit 1

  deploy_js "demo:shout" function "" "" "$SHOUT_JS"
  is_2xx || { echo "seed deploy failed ($RC): $BODY"; exit 1; }
  req PUT "$BASE/v1/library/book/1" '{"title":"Book 1"}'
  [ "$RC" = 201 ] || { echo "seed library/book/1 failed ($RC): $BODY"; exit 1; }

  # The proxy is the only way to the host that the bridge is given; the prefix is its path.
  req GET "$PBASE/.well-known/restact"
  if is_2xx && printf '%s' "$BODY" | jq -e '.service.features | length > 0' >/dev/null 2>&1; then
    ok "precondition: the proxy serves discovery at <base>/.well-known/restact"
  else
    bad "precondition: discovery through the proxy ($RC): $BODY"
  fi
  req GET "http://127.0.0.1:$PROXY_PORT/.well-known/restact"
  if [ "$RC" = 404 ]; then
    ok "precondition: the proxy answers nothing outside the prefix (the origin's root is 404)"
  else
    bad "precondition: the origin root must be 404 through the proxy, got $RC"
  fi
  : >"$PROXY_DIR/hits.log"

  mcp_start RESTACT_MCP_HOST_URL="$PBASE"

  mcp_req tools/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '[.result.tools[].name] | index("invoke_verb") != null' >/dev/null 2>&1 \
      && hit "GET $PREFIX/.well-known/restact"; then
    ok "discovery: tools/list is built from <base>/.well-known/restact"
  else
    bad "discovery through the prefixed base ($MCP_ERR / $BODY) hits: $(tr '\n' ';' <"$PROXY_DIR/hits.log")"
  fi

  mcp_req tools/call '{"name":"invoke_verb","arguments":{"route":"demo:shout","input":{"name":"prefix"}}}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.isError != true and .result.structuredContent.shout == "PREFIX!"' >/dev/null 2>&1 \
      && hit "GET $PREFIX/v1/demo:shout"; then
    ok "tool call: invoke_verb reaches <base>/v1/demo:shout and returns the verb's output"
  else
    bad "tool call through the prefixed base ($MCP_ERR / $BODY) hits: $(tr '\n' ';' <"$PROXY_DIR/hits.log")"
  fi

  mcp_req resources/list '{}'
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e --arg u "$PBASE/v1/library/book/1" '[.result.resources[].uri] | index($u) != null' >/dev/null 2>&1; then
    ok "resources/list: the object's URI carries the prefix ($PBASE/v1/library/book/1)"
  else
    bad "resources/list under the prefixed base ($MCP_ERR / $BODY)"
  fi

  mcp_req resources/read "$(jq -nc --arg uri "$PBASE/v1/library/book/1" '{uri: $uri}')"
  if [ -z "$MCP_ERR" ] && printf '%s' "$BODY" | jq -e '.result.contents[0].text | fromjson | .title == "Book 1"' >/dev/null 2>&1 \
      && hit "GET $PREFIX/v1/library/book/1"; then
    ok "resource read: <base>/v1/library/book/1 returns the object"
  else
    bad "resource read through the prefixed base ($MCP_ERR / $BODY) hits: $(tr '\n' ';' <"$PROXY_DIR/hits.log")"
  fi

  if hit "GET $PREFIX/openapi.json"; then
    ok "the advertised OpenAPI document (service.openapi, a reference) is fetched under the prefix"
  else
    bad "service.openapi was not requested under the prefix: $(tr '\n' ';' <"$PROXY_DIR/hits.log")"
  fi

  if grep -q '^MISS ' "$PROXY_DIR/hits.log"; then
    bad "a request left the prefix: $(grep '^MISS ' "$PROXY_DIR/hits.log" | tr '\n' ';')"
  else
    ok "no request left the prefix (the proxy logged no MISS)"
  fi

  mcp_stop
  stop_host
  stop_proxy
}

run_prefix_round

summary
