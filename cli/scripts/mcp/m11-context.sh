#!/usr/bin/env bash
# M11 — `restact mcp` takes its host and bearer from the selected CLI context (restact#486, design
# cli.md 2.4 and 3.2). Target precedence: `--url`, `--context`, RESTACT_URL, RESTACT_CONTEXT, the
# config's current-context. RESTACT_MCP_HOST_URL / RESTACT_MCP_HOSTS / RESTACT_MCP_BEARER* win,
# unchanged, when set. A context's stored token goes only to that context's own origin (T6): a
# --url (or RESTACT_MCP_HOST_URL) target is ad hoc and never gets it.
#
# The proof of "which token was sent" is an authenticated tool call: ctx:whoami returns the
# caller's subject, so alice's token answers "alice", bob's "bob", and no token "anonymous". The
# "not sent" rows also run against a sink that records every request header, and assert the
# sink was hit at all (an unreached sink would pass vacuously).
#
# Ports: RESTACT_TEST_PORT (restactd), +1 (the recording sink), +2 (nothing listens).
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner
command -v python3 >/dev/null 2>&1 || { echo "this suite needs python3 for the recording sink"; exit 2; }

test_host_kill_port
test_host_preflight

SINK_PORT=$((RESTACT_TEST_PORT + 1))
DEAD_PORT=$((RESTACT_TEST_PORT + 2))
SINK_URL="http://127.0.0.1:$SINK_PORT"
DEAD_URL="http://127.0.0.1:$DEAD_PORT"
for pp in "$SINK_PORT" "$DEAD_PORT"; do
  if python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)' "$pp"; then
    echo "m11: port $pp is in use; pick a RESTACT_TEST_PORT whose next two ports are free"; exit 2
  fi
done

CLI_BIN="${RESTACT_BIN:-$REPO_ROOT/target/debug/restact}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/restact-m11.XXXXXX")"
CFGDIR="$WORK/cfg"; CFG="$CFGDIR/config.toml"; CRED="$CFGDIR/credentials.toml"; HOMED="$WORK/home"
SINK_LOG="$WORK/sink.log"; SINK_PID=""
mkdir -p "$HOMED"

cleanup_m11() {
  [ -n "$SINK_PID" ] && { kill "$SINK_PID" 2>/dev/null; wait "$SINK_PID" 2>/dev/null; }
  rm -rf "$WORK"
}
trap 'cleanup_m11; mcp_stop; stop_host' EXIT

ALICE=$(mint '{"sub":"alice","exp":9999999999}')
BOB=$(mint '{"sub":"bob","exp":9999999999}')
ROOT_JWT=$(mint '{"sub":"root","exp":9999999999}')

# Variables a developer shell may carry; every bridge launch below drops them first.
CLEAN=(-u RESTACT_MCP_HOST_URL -u RESTACT_MCP_HOSTS -u RESTACT_MCP_BEARER -u RESTACT_URL -u RESTACT_CONTEXT -u RESTACT_TOKEN)
BASE_ENV=(HOME="$HOMED" RESTACT_CONFIG="$CFG")

# cli <args...> : the real restact CLI against the private config (stdin: $STDIN_DATA).
cli() {
  printf '%s' "${STDIN_DATA-}" | env -i PATH="$PATH" HOME="$HOMED" RESTACT_CONFIG="$CFG" "$CLI_BIN" "$@" >"$WORK/cli.out" 2>"$WORK/cli.err"
}

# Starts a sink that records the raw request head of every request and answers 404.
start_sink() {
  : >"$SINK_LOG"
  python3 -I -c '
import http.server, sys
log = sys.argv[2]
class H(http.server.BaseHTTPRequestHandler):
    def _rec(self):
        with open(log, "a") as f:
            f.write(self.command + " " + self.path + "\n")
            for k, v in self.headers.items():
                f.write("  " + k + ": " + v + "\n")
        body = b"{}"
        self.send_response(404)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    do_GET = do_POST = do_PUT = do_DELETE = _rec
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
' "$SINK_PORT" "$SINK_LOG" &
  SINK_PID=$!
  for _ in $(seq 1 50); do
    python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)' "$SINK_PORT" && return 0
    sleep 0.1
  done
  return 1
}

# whoami_subject -> the caller subject the host saw for ctx:whoami through the live bridge session.
whoami_subject() {
  [ -n "${MCP_PID:-}" ] || { echo NONE; return; }
  mcp_req tools/call '{"name":"invoke_verb","arguments":{"route":"ctx:whoami"}}'
  printf '%s' "$BODY" | jq -r '.result.structuredContent.subject // "NONE"' 2>/dev/null
}

[ -x "$CLI_BIN" ] || { echo "restact binary missing at $CLI_BIN; build: cargo build -p restact"; exit 2; }

say "M11 — restact mcp: host and bearer from the selected context"

start_host RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit || exit 1
# exec=public: the verb must run for any caller (anonymous included) so the subject it reports is the
# only thing that differs between the rows.
out=$(curl -gs -w $'\n%{http_code}' -X POST -H 'content-type: text/javascript' -H "authorization: Bearer $ROOT_JWT" \
  --data-binary 'function invoke() { return { subject: caller.isAnonymous() ? "anonymous" : caller.subject() }; }' \
  "$BASE/v1/modules?verb=ctx:whoami&kind=function&lang=text/javascript&wall_ms=30000&exec=public")
RC="${out##*$'\n'}"; BODY="${out%$'\n'*}"
if [ "$RC" = 201 ]; then ok "seed ctx:whoami (201)"; else bad "seed ctx:whoami ($RC): $BODY"; fi

# The host answers alice's token with "alice", bob's with "bob", no token with "anonymous".
req GET "$BASE/v1/ctx:whoami" "" "$ALICE"; [ "$(printf '%s' "$BODY" | jq -r .subject 2>/dev/null)" = alice ] && ok "host: alice's token is subject alice" || bad "host whoami (alice): $RC $BODY"
req GET "$BASE/v1/ctx:whoami" "" "";        [ "$(printf '%s' "$BODY" | jq -r .subject 2>/dev/null)" = anonymous ] && ok "host: no token is subject anonymous" || bad "host whoami (anon): $RC $BODY"

# Contexts: alice -> the host with alice's token; dead -> nothing listens, with bob's token.
STDIN_DATA="$ALICE"$'\n' cli context add alice --url "$BASE" --token-stdin --use
[ $? -eq 0 ] && ok "context alice added (token via stdin) and selected" || bad "context add alice: $(cat "$WORK/cli.err")"
STDIN_DATA="$BOB"$'\n' cli context add dead --url "$DEAD_URL" --token-stdin
[ $? -eq 0 ] && ok "context dead added" || bad "context add dead: $(cat "$WORK/cli.err")"
STDIN_DATA=""
chmod 600 "$CFG" "$CRED" 2>/dev/null

# -- 1. nothing set: the current context supplies URL and token ----------------------------------
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
if [ -z "$MCP_ERR" ] && [ "$(printf '%s' "$BODY" | jq -r '.result.serverInfo.name // ""')" = "restact-mcp" ]; then
  ok "context: initialize succeeds with no RESTACT_MCP_* target variable set (serverInfo.name stays restact-mcp)"
else
  bad "context: initialize ($MCP_ERR / $BODY); stderr: $(head -c 300 "$MCP_STDERR_LOG" 2>/dev/null)"
fi
got=$(whoami_subject)
if [ "$got" = alice ]; then ok "context: the current context's URL and token are used (ctx:whoami answers alice)"
else bad "context: ctx:whoami answered '$got', wanted alice ($BODY)"; fi
mcp_stop

# -- 2. --context selects another context ---------------------------------------------------------
cli context use dead
mcp_stop; MCP_ARGS=(--context alice)
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
got=$(whoami_subject)
if [ "$got" = alice ]; then ok "--context alice beats current-context dead (ctx:whoami answers alice)"
else bad "--context alice: ctx:whoami answered '$got', wanted alice ($BODY)"; fi
mcp_stop
cli context use alice

# -- 3. RESTACT_URL / RESTACT_CONTEXT follow the CLI's precedence -----------------------------------
cli context use dead
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_CONTEXT=alice
got=$(whoami_subject)
if [ "$got" = alice ]; then ok "RESTACT_CONTEXT=alice beats current-context dead (ctx:whoami answers alice)"
else bad "RESTACT_CONTEXT=alice: ctx:whoami answered '$got', wanted alice ($BODY)"; fi
mcp_stop
cli context use alice

# -- 4. --url overrides the context, and the context's token does not follow it --------------------
# The ad hoc target is the real host; the current context (alice) names the same host, but a --url
# target never gets a stored token, so the caller is anonymous.
MCP_ARGS=(--url "$BASE")
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
got=$(whoami_subject)
if [ "$got" = anonymous ]; then ok "--url: the URL wins and no context token is sent (ctx:whoami answers anonymous)"
else bad "--url: ctx:whoami answered '$got', wanted anonymous ($BODY)"; fi
mcp_stop

# -- 5. a context token never reaches a different origin (recording sink) --------------------------
start_sink && ok "sink listening on :$SINK_PORT" || bad "sink did not start"
MCP_ARGS=(--url "$SINK_URL")
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
[ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
mcp_stop
sleep 0.3
hits=$(grep -c '^[A-Z]* ' "$SINK_LOG" 2>/dev/null || true)
if [ "${hits:-0}" -ge 1 ]; then ok "sink: --url made the bridge talk to the sink ($hits request(s)); the intercept fired"
else bad "sink: --url $SINK_URL was never contacted (log: $(head -c 200 "$SINK_LOG"))"; fi
if grep -qiE 'authorization|'"$ALICE"'|'"$BOB" "$SINK_LOG" 2>/dev/null; then
  bad "sink: a context token or Authorization header reached a --url origin: $(grep -iE 'authorization' "$SINK_LOG" | head -2)"
else ok "sink: no Authorization header and no context token reached the --url origin"; fi

# Same for the explicit RESTACT_MCP_HOST_URL: the env URL is ad hoc, so the context token stays home.
: >"$SINK_LOG"
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_HOST_URL="$SINK_URL"
[ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
mcp_stop
sleep 0.3
hits=$(grep -c '^[A-Z]* ' "$SINK_LOG" 2>/dev/null || true)
[ "${hits:-0}" -ge 1 ] && ok "sink: RESTACT_MCP_HOST_URL reached the sink ($hits request(s))" || bad "sink: RESTACT_MCP_HOST_URL $SINK_URL never contacted"
if grep -qiE 'authorization|'"$ALICE"'|'"$BOB" "$SINK_LOG" 2>/dev/null; then
  bad "sink: a context token reached RESTACT_MCP_HOST_URL's origin"
else ok "sink: no context token reached RESTACT_MCP_HOST_URL's origin"; fi

# -- 6. explicit RESTACT_MCP_HOST_URL / RESTACT_MCP_BEARER win, unchanged ---------------------------
cli context use dead
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB"
got=$(whoami_subject)
if [ "$got" = bob ]; then ok "RESTACT_MCP_HOST_URL + RESTACT_MCP_BEARER beat the context (current-context dead): ctx:whoami answers bob"
else bad "explicit env: ctx:whoami answered '$got', wanted bob ($BODY)"; fi
mcp_stop
cli context use alice
# The explicit URL alone beats the context's URL, and keeps today's meaning: no bearer, anonymous.
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_HOST_URL="$BASE"
got=$(whoami_subject)
if [ "$got" = anonymous ]; then ok "RESTACT_MCP_HOST_URL alone: anonymous, the context's alice token is not borrowed"
else bad "RESTACT_MCP_HOST_URL alone: ctx:whoami answered '$got', wanted anonymous ($BODY)"; fi
mcp_stop
# A bearer alone (no URL) is the explicit-variable case too: it wins over the context's token.
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_BEARER="$BOB"
got=$(whoami_subject)
if [ "$got" = bob ]; then ok "RESTACT_MCP_BEARER set: it wins over the context's token (the context still supplies the URL)"
else bad "RESTACT_MCP_BEARER alone: ctx:whoami answered '$got', wanted bob ($BODY)"; fi
mcp_stop

# -- 7. an untrusted config: a context URL with a token needs a config only you can write ------------
chmod 664 "$CFG"
out_err="$WORK/untrusted.err"
timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" "$VBIN" mcp </dev/null >"$WORK/untrusted.out" 2>"$out_err"
rc=$?
if [ "$rc" = 2 ]; then ok "group-writable config.toml + a stored token: restact mcp refuses (exit 2)"
else bad "group-writable config: wanted exit 2, got $rc; stderr: $(head -c 300 "$out_err")"; fi
grep -q 'chmod' "$out_err" && ok "the refusal names the fix (chmod)" || bad "the refusal does not name chmod: $(head -c 300 "$out_err")"
[ ! -s "$WORK/untrusted.out" ] && ok "nothing was written to stdout on the refusal" || bad "stdout not empty on refusal: $(head -c 200 "$WORK/untrusted.out")"
chmod 600 "$CFG"

stop_host
summary
