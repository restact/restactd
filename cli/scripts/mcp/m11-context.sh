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
# Review round 1 (restact#486) rows: RESTACT_TOKEN follows the same trusted-config rule as a stored
# token; with RESTACT_MCP_LISTEN set the context supplies the URL only, never a token (only an
# explicit RESTACT_MCP_BEARER is lent to header-less HTTP clients); --json never puts a startup
# error on the MCP wire (stdout).
#
# Ports: RESTACT_TEST_PORT (restactd), +1 (the recording sink), +2 (nothing listens), +3 (the
# bridge's own HTTP listener, RESTACT_MCP_LISTEN rows), and 127.0.0.1:8080 (the built-in fallback's
# recording sink, section 9b, bound after m11's host has stopped; held by another process it SKIPs,
# or fails when CI is set).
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
LISTEN_PORT=$((RESTACT_TEST_PORT + 3))
for pp in "$SINK_PORT" "$DEAD_PORT" "$LISTEN_PORT"; do
  if python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)' "$pp"; then
    echo "m11: port $pp is in use; pick a RESTACT_TEST_PORT whose next three ports are free"; exit 2
  fi
done

CLI_BIN="${RESTACT_BIN:-$REPO_ROOT/target/debug/restact}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/restact-m11.XXXXXX")"
CFGDIR="$WORK/cfg"; CFG="$CFGDIR/config.toml"; CRED="$CFGDIR/credentials.toml"; HOMED="$WORK/home"
SINK_LOG="$WORK/sink.log"; SINK_PID=""; BR_PID=""
mkdir -p "$HOMED"

cleanup_m11() {
  [ -n "$BR_PID" ] && { kill "$BR_PID" 2>/dev/null; wait "$BR_PID" 2>/dev/null; }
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
  local port="${1:-$SINK_PORT}"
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
' "$port" "$SINK_LOG" &
  SINK_PID=$!
  for _ in $(seq 1 50); do
    python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)' "$port" && return 0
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

# Which token was sent is proved by the name the verb reads, so verbs see real identities (ADR-0173 D1).
start_host RESTACT_IDENTITY_DISCLOSE_REAL=1 RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit || exit 1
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
# The ad hoc target is the real host under a DIFFERENT url than alice's context names (localhost, not
# 127.0.0.1), so a pass proves the --url was the one chosen (the context url would be 127.0.0.1) and
# that its stored token stayed home: the caller is anonymous.
ALT_URL="http://localhost:$RESTACT_TEST_PORT"
MCP_ARGS=(--url "$ALT_URL")
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
got=$(whoami_subject)
if [ "$got" = anonymous ]; then ok "--url $ALT_URL: the URL wins and no context token is sent (ctx:whoami answers anonymous)"
else bad "--url: ctx:whoami answered '$got', wanted anonymous ($BODY)"; fi
mcp_stop

# RESTACT_URL is the same ad hoc target one rung down: with current-context dead, only RESTACT_URL
# can have reached the host; and it gets no stored token either.
cli context use dead
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_URL="$BASE"
got=$(whoami_subject)
if [ "$got" = anonymous ]; then ok "RESTACT_URL beats current-context dead and carries no stored token (ctx:whoami answers anonymous)"
else bad "RESTACT_URL: ctx:whoami answered '$got', wanted anonymous ($BODY)"; fi
mcp_stop
cli context use alice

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


# -- 8. --url / --context with RESTACT_MCP_HOST_URL / RESTACT_MCP_HOSTS: a usage error ---------------
# The explicit variables and the flags name two targets; the bridge refuses (exit 2) and, being on the
# MCP wire, writes nothing to stdout. The --json rows are the review-round-1 gap: a startup usage error
# under `restact --json mcp` must not put the JSON error envelope on stdout (it is the MCP wire).
usage_row() { # <label> <expected-stdout: empty|any> <env...> -- <restact args...>
  local label="$1" envs=() args=()
  shift
  while [ "$1" != -- ]; do envs+=("$1"); shift; done
  shift; args=("$@")
  timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" ${envs[@]+"${envs[@]}"} "$VBIN" ${args[@]+"${args[@]}"} </dev/null >"$WORK/u.out" 2>"$WORK/u.err"
  U_RC=$?
  U_LABEL="$label"
}
usage_row "--url + RESTACT_MCP_HOST_URL" RESTACT_MCP_HOST_URL="$BASE" -- mcp --url "$BASE"
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC ($(head -c 200 "$WORK/u.err"))"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout" || bad "$U_LABEL: stdout not empty: $(head -c 200 "$WORK/u.out")"
grep -q 'RESTACT_MCP_HOST_URL' "$WORK/u.err" && ok "$U_LABEL: stderr names the variable" || bad "$U_LABEL: stderr does not name RESTACT_MCP_HOST_URL: $(head -c 200 "$WORK/u.err")"
usage_row "--context + RESTACT_MCP_HOSTS" RESTACT_MCP_HOSTS="a=$BASE" -- mcp --context alice
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC ($(head -c 200 "$WORK/u.err"))"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout" || bad "$U_LABEL: stdout not empty: $(head -c 200 "$WORK/u.out")"
usage_row "--json mcp --url + RESTACT_MCP_HOST_URL" RESTACT_MCP_HOST_URL="$BASE" -- --json mcp --url "$BASE"
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout (the MCP wire stays clean)" || bad "$U_LABEL: the usage error went to stdout: $(head -c 200 "$WORK/u.out")"
grep -q 'RESTACT_MCP_HOST_URL' "$WORK/u.err" && ok "$U_LABEL: the message is on stderr" || bad "$U_LABEL: stderr empty or unnamed: $(head -c 200 "$WORK/u.err")"
usage_row "--json mcp --bogus (clap parse error)" -- --json mcp --bogus-flag
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout" || bad "$U_LABEL: the parse error went to stdout: $(head -c 200 "$WORK/u.out")"
# The ALLOW_* switches parse strictly: a value outside 1/true/on/yes, 0/false/off/no is a startup
# error naming the variable, never a silently open (or closed) gate (restact#650).
usage_row "RESTACT_MCP_ALLOW_DEPLOY=maybe" RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_DEPLOY=maybe -- mcp
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC ($(head -c 200 "$WORK/u.err"))"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout" || bad "$U_LABEL: stdout not empty: $(head -c 200 "$WORK/u.out")"
grep -q 'RESTACT_MCP_ALLOW_DEPLOY' "$WORK/u.err" && ok "$U_LABEL: stderr names the variable" || bad "$U_LABEL: stderr does not name the variable: $(head -c 200 "$WORK/u.err")"
grep -q 'maybe' "$WORK/u.err" && bad "$U_LABEL: stderr echoes the value" || ok "$U_LABEL: stderr does not echo the value"
usage_row "RESTACT_MCP_ALLOW_DEPLOY= (empty)" RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_DEPLOY= -- mcp
[ "$U_RC" = 2 ] && ok "$U_LABEL: exit 2" || bad "$U_LABEL: wanted exit 2, got $U_RC ($(head -c 200 "$WORK/u.err"))"
[ ! -s "$WORK/u.out" ] && ok "$U_LABEL: nothing on stdout" || bad "$U_LABEL: stdout not empty: $(head -c 200 "$WORK/u.out")"
# Control: other subcommands keep the --json contract (one envelope on stdout).
usage_row "--json get --bogus (not mcp)" -- --json get --bogus-flag
if [ "$U_RC" = 2 ] && [ -s "$WORK/u.out" ]; then ok "$U_LABEL: other subcommands still print the --json envelope on stdout"
else bad "$U_LABEL: wanted exit 2 and an envelope on stdout, got rc=$U_RC out='$(head -c 100 "$WORK/u.out")'"; fi

# -- 9. RESTACT_TOKEN: reaches an ad hoc --url, not RESTACT_MCP_HOST_URL's target ---------------------
sink_rows() { # <label> -> 1+ sink hit count in $SINK_HITS
  sleep 0.3
  SINK_HITS=$(grep -c '^[A-Z]* ' "$SINK_LOG" 2>/dev/null || true)
}
: >"$SINK_LOG"
MCP_ARGS=(--url "$SINK_URL")
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_TOKEN="$BOB"
[ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
mcp_stop; sink_rows
[ "${SINK_HITS:-0}" -ge 1 ] && ok "sink: --url with RESTACT_TOKEN reached the sink ($SINK_HITS request(s)); the intercept fired" || bad "sink: --url + RESTACT_TOKEN never contacted the sink"
if grep -qi "^  authorization: Bearer $BOB\$" "$SINK_LOG"; then ok "RESTACT_TOKEN reaches an ad hoc --url target (the CLI's own rule)"
else bad "RESTACT_TOKEN did not reach the --url target: $(grep -i authorization "$SINK_LOG" | head -2)"; fi

: >"$SINK_LOG"
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_HOST_URL="$SINK_URL" RESTACT_TOKEN="$BOB"
[ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
mcp_stop; sink_rows
[ "${SINK_HITS:-0}" -ge 1 ] && ok "sink: RESTACT_MCP_HOST_URL reached the sink with RESTACT_TOKEN set ($SINK_HITS request(s))" || bad "sink: RESTACT_MCP_HOST_URL + RESTACT_TOKEN never contacted the sink"
if grep -qiE "authorization|$BOB" "$SINK_LOG"; then bad "RESTACT_TOKEN was sent although RESTACT_MCP_HOST_URL names the target: $(grep -i authorization "$SINK_LOG" | head -2)"
else ok "RESTACT_TOKEN is NOT sent when RESTACT_MCP_HOST_URL is set"; fi

# -- 10. RESTACT_TOKEN to a context URL needs a trusted config (B2) --------------------------------
# A group-writable config can name any URL: any token sent to it, RESTACT_TOKEN included, is refused.
chmod 664 "$CFG"
for v in RESTACT_TOKEN RESTACT_MCP_BEARER; do
  timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" "$v=$BOB" "$VBIN" mcp </dev/null >"$WORK/t.out" 2>"$WORK/t.err"
  rc=$?
  if [ "$rc" = 2 ]; then ok "group-writable config.toml + $v + a context URL: restact mcp refuses (exit 2)"
  else bad "group-writable config + $v: wanted exit 2, got $rc; stderr: $(head -c 300 "$WORK/t.err")"; fi
  grep -q 'chmod' "$WORK/t.err" && ok "$v refusal names the fix (chmod)" || bad "$v refusal does not name chmod: $(head -c 300 "$WORK/t.err")"
  [ ! -s "$WORK/t.out" ] && ok "$v refusal: nothing on stdout" || bad "$v refusal: stdout not empty"
done
# Control: the same config with RESTACT_TOKEN but an ad hoc --url sends no config-derived URL, so no refusal.
timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_TOKEN="$BOB" "$VBIN" mcp --url "$BASE" </dev/null >"$WORK/t.out" 2>"$WORK/t.err"
rc=$?
[ "$rc" != 2 ] && ok "group-writable config + RESTACT_TOKEN + an ad hoc --url: no config refusal (exit $rc)" || bad "ad hoc --url was refused (exit 2): $(head -c 300 "$WORK/t.err")"
chmod 600 "$CFG"

# -- 11. RESTACT_MCP_LISTEN: the context supplies the URL only, never a token (B3) --------------------
# On the HTTP transport the configured bearer answers any request without an Authorization header.
# Lending a stored context token (or RESTACT_TOKEN) to every unauthenticated client would widen the
# exposure; only an explicit RESTACT_MCP_BEARER is lent, as before.
LURL="http://127.0.0.1:$LISTEN_PORT/mcp"
h_post() { # <json> [bearer] [sid] -> RC, BODY, HDRS
  local hdr args out
  hdr=$(mktemp "${TMPDIR:-/tmp}/m11-context.XXXXXX")
  args=(-sS -D "$hdr" -X POST "$LURL" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' -w $'\n%{http_code}' --data-binary "$1")
  [ -n "${2:-}" ] && args+=(-H "Authorization: Bearer $2")
  [ -n "${3:-}" ] && args+=(-H "mcp-session-id: $3")
  out=$(curl "${args[@]}"); RC="${out##*$'\n'}"; BODY="${out%$'\n'*}"
  HDRS=$(tr -d '\r' <"$hdr"); rm -f "$hdr"
}
h_json() { case "$BODY" in "{"*) printf '%s' "$BODY";; *) printf '%s\n' "$BODY" | grep '^data: {' | tail -1 | sed 's/^data: //';; esac; }
# h_session [bearer] -> HSID after initialize + initialized (no Authorization unless given).
h_session() {
  h_post '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"restact-mcp-blackbox","version":"0.0.0"}}}' "${1:-}"
  HSID=$(printf '%s\n' "$HDRS" | grep -i '^mcp-session-id:' | tail -1 | cut -d: -f2- | sed 's/^[[:space:]]*//')
  [ -n "$HSID" ] || return 1
  h_post '{"jsonrpc":"2.0","method":"notifications/initialized"}' "${1:-}" "$HSID"
}
start_listener() { # <env...> -- <restact mcp args...>
  local envs=()
  while [ "$1" != -- ]; do envs+=("$1"); shift; done
  shift
  env "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_LISTEN="127.0.0.1:$LISTEN_PORT" ${envs[@]+"${envs[@]}"} "$VBIN" mcp "$@" >"$WORK/br.out" 2>"$WORK/br.err" </dev/null &
  BR_PID=$!
  for _ in $(seq 1 150); do
    curl -sS -o /dev/null "$LURL" >/dev/null 2>&1; [ $? -ne 7 ] && return 0
    kill -0 "$BR_PID" 2>/dev/null || break
    sleep 0.1
  done
  echo "listener did not come up: $(head -c 300 "$WORK/br.err")"; return 1
}
stop_listener() {
  [ -n "$BR_PID" ] && { kill "$BR_PID" 2>/dev/null; wait "$BR_PID" 2>/dev/null; }
  BR_PID=""
  for _ in $(seq 1 50); do curl -sS -o /dev/null "$LURL" >/dev/null 2>&1; [ $? -eq 7 ] && break; sleep 0.1; done
}
# sinkctx: a context whose URL is the sink, with a stored token.
STDIN_DATA="$ALICE"$'\n' cli context add sinkctx --url "$SINK_URL" --token-stdin
[ $? -eq 0 ] && ok "context sinkctx added (stored token alice, url = the sink)" || bad "context add sinkctx: $(cat "$WORK/cli.err")"
STDIN_DATA=""; chmod 600 "$CFG" "$CRED" 2>/dev/null

# listen_sink_row <label> <env...> -- <args...> : header-less initialize + tools/list; leaves the sink log.
listen_sink_run() {
  : >"$SINK_LOG"
  start_listener "$@" || { bad "listener failed to start"; return 1; }
  if h_session; then h_post '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' "" "$HSID"; else bad "HTTP initialize failed ($RC): $BODY"; fi
  stop_listener
  sleep 0.3
  SINK_HITS=$(grep -c '^[A-Z]* ' "$SINK_LOG" 2>/dev/null || true)
}
listen_sink_run -- --context sinkctx
[ "${SINK_HITS:-0}" -ge 1 ] && ok "LISTEN + stored context token: the bridge talked to the sink ($SINK_HITS request(s)); the intercept fired" || bad "LISTEN + stored context token: the sink was never contacted ($(head -c 200 "$WORK/br.err"))"
if grep -qiE "authorization|$ALICE" "$SINK_LOG"; then bad "LISTEN: the stored context token was lent to a header-less HTTP client: $(grep -i authorization "$SINK_LOG" | head -2)"
else ok "LISTEN: a header-less client's request carries no Authorization (the context supplies the URL only)"; fi

listen_sink_run RESTACT_TOKEN="$BOB" -- --url "$SINK_URL"
[ "${SINK_HITS:-0}" -ge 1 ] && ok "LISTEN + RESTACT_TOKEN: the bridge talked to the sink ($SINK_HITS request(s))" || bad "LISTEN + RESTACT_TOKEN: the sink was never contacted"
if grep -qiE "authorization|$BOB" "$SINK_LOG"; then bad "LISTEN: RESTACT_TOKEN was lent to a header-less HTTP client: $(grep -i authorization "$SINK_LOG" | head -2)"
else ok "LISTEN: RESTACT_TOKEN is not lent to header-less HTTP clients"; fi

# Companion: an explicit RESTACT_MCP_BEARER is still the fallback identity, exactly as before.
listen_sink_run RESTACT_MCP_BEARER="$BOB" RESTACT_MCP_ALLOW_SHARED_LISTENER=1 -- --context sinkctx
[ "${SINK_HITS:-0}" -ge 1 ] && ok "LISTEN + RESTACT_MCP_BEARER: the bridge talked to the sink ($SINK_HITS request(s))" || bad "LISTEN + RESTACT_MCP_BEARER: the sink was never contacted"
if grep -qi "^  authorization: Bearer $BOB\$" "$SINK_LOG"; then ok "LISTEN: an explicit RESTACT_MCP_BEARER is lent to a header-less client (unchanged)"
else bad "LISTEN: explicit RESTACT_MCP_BEARER not sent: $(grep -i authorization "$SINK_LOG" | head -2)"; fi
if grep -qi "$ALICE" "$SINK_LOG"; then bad "LISTEN: the stored token leaked next to the explicit bearer"; else ok "LISTEN: the explicit bearer, not the stored token, is what was sent"; fi

# End to end against the real host: context alice, LISTEN set, header-less call is anonymous; a call
# that brings its own Authorization is that caller.
start_listener -- || bad "listener failed to start (real host)"
if h_session; then
  h_post '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"invoke_verb","arguments":{"route":"ctx:whoami"}}}' "" "$HSID"
  got=$(h_json | jq -r '.result.structuredContent.subject // "NONE"' 2>/dev/null)
  if [ "$got" = anonymous ]; then ok "LISTEN + context alice: a header-less call runs as anonymous, not alice"
  else bad "LISTEN + context alice: header-less ctx:whoami answered '$got', wanted anonymous"; fi
  h_post '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"invoke_verb","arguments":{"route":"ctx:whoami"}}}' "$BOB" "$HSID"
  got=$(h_json | jq -r '.result.structuredContent.subject // "NONE"' 2>/dev/null)
  if [ "$got" = bob ]; then ok "LISTEN: a client's own Authorization still decides the caller (bob)"
  else bad "LISTEN: per-request bearer ctx:whoami answered '$got', wanted bob"; fi
else bad "HTTP initialize against the real host failed ($RC): $BODY"; fi
stop_listener

# -- 12. LISTEN + a context URL needs a trusted config, whatever the token source (round 2, N1) -------
# Under RESTACT_MCP_LISTEN each HTTP client's own Authorization header is forwarded to the context's
# URL, so a config another user can write (mode 664) could aim that URL at their server. The bridge
# refuses to start (exit 2, names chmod, nothing on stdout) and the sink never sees a request.
chmod 664 "$CFG"
: >"$SINK_LOG"
env "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_LISTEN="127.0.0.1:$LISTEN_PORT" "$VBIN" mcp --context sinkctx </dev/null >"$WORK/n1.out" 2>"$WORK/n1.err" &
BR_PID=$!
N1_RC=""
for _ in $(seq 1 50); do
  if ! kill -0 "$BR_PID" 2>/dev/null; then wait "$BR_PID"; N1_RC=$?; BR_PID=""; break; fi
  sleep 0.1
done
if [ -n "$BR_PID" ]; then
  # Still up: drive a client that brings its own bearer, as the attacker's recording sink would see it.
  for _ in $(seq 1 50); do curl -sS -o /dev/null "$LURL" >/dev/null 2>&1; [ $? -ne 7 ] && break; sleep 0.1; done
  if h_session "$BOB"; then h_post '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' "$BOB" "$HSID"; fi
  stop_listener
fi
sleep 0.3
SINK_HITS=$(grep -c '^[A-Z]* ' "$SINK_LOG" 2>/dev/null || true)
if [ "$N1_RC" = 2 ]; then ok "LISTEN + group-writable config + a context URL: restact mcp refuses (exit 2)"
else bad "LISTEN + group-writable config + a context URL: wanted exit 2, got '${N1_RC:-still running}'; the sink saw $SINK_HITS request(s): $(grep -i authorization "$SINK_LOG" | head -1)"; fi
grep -q 'chmod' "$WORK/n1.err" && ok "LISTEN refusal names the fix (chmod)" || bad "LISTEN refusal does not name chmod: $(head -c 300 "$WORK/n1.err")"
[ ! -s "$WORK/n1.out" ] && ok "LISTEN refusal: nothing on stdout" || bad "LISTEN refusal: stdout not empty: $(head -c 200 "$WORK/n1.out")"
if [ "${SINK_HITS:-0}" -eq 0 ] && ! grep -qiE "authorization|$BOB" "$SINK_LOG"; then ok "LISTEN refusal: the sink was never hit, no client bearer left the bridge"
else bad "LISTEN: the config-derived URL received a request ($SINK_HITS) carrying: $(grep -i authorization "$SINK_LOG" | head -1)"; fi
# Control: the same 664 config and LISTEN with an ad hoc --url reads no config trust and still starts.
start_listener -- --url "$SINK_URL" && ok "LISTEN + group-writable config + an ad hoc --url: the bridge still starts" || bad "LISTEN + ad hoc --url was refused: $(head -c 300 "$WORK/br.err")"
stop_listener
chmod 600 "$CFG"

# -- 13. RESTACT_MCP_HOST_URL / RESTACT_MCP_HOSTS: a token over plain http:// off the box (restact#640) ---
# The bridge refuses to start (exit 2, nothing on stdout, names the host and the opt-out, never echoes the
# token) when it would send a token to a non-loopback http:// target: RESTACT_MCP_BEARER, a per-host
# RESTACT_MCP_BEARER_<NAME>, or any target under RESTACT_MCP_LISTEN (each client's bearer is forwarded).
# RESTACT_MCP_ALLOW_PLAINTEXT=1 accepts the risk. 192.0.2.1 is reserved TEST-NET-1 (RFC 5737): a refusal
# needs no network, and the controls never get an answer from it.
OFF_BOX="http://192.0.2.1:9"
plain_row() { # <label> <host-fragment> <env...> -- : run `restact mcp` (stdio, stdin closed), expect the refusal
  local label="$1" frag="$2"; shift 2
  local envs=()
  while [ "$1" != -- ]; do envs+=("$1"); shift; done
  timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" ${envs[@]+"${envs[@]}"} "$VBIN" mcp </dev/null >"$WORK/p.out" 2>"$WORK/p.err"
  local rc=$?
  [ "$rc" = 2 ] && ok "$label: refused (exit 2)" || bad "$label: wanted exit 2, got $rc: $(head -c 300 "$WORK/p.err")"
  [ ! -s "$WORK/p.out" ] && ok "$label: nothing on stdout" || bad "$label: stdout not empty: $(head -c 200 "$WORK/p.out")"
  grep -q 'plain http' "$WORK/p.err" && grep -q "$frag" "$WORK/p.err" && grep -q 'RESTACT_MCP_ALLOW_PLAINTEXT' "$WORK/p.err" \
    && ok "$label: the message names plaintext, $frag and the opt-out" || bad "$label: message lacks plaintext/$frag/opt-out: $(head -c 300 "$WORK/p.err")"
  ! grep -q "$BOB" "$WORK/p.err" && ok "$label: the token is not echoed" || bad "$label: the token leaked into the message"
}
plain_row "HOST_URL + BEARER on remote http" 192.0.2.1 RESTACT_MCP_HOST_URL="$OFF_BOX" RESTACT_MCP_BEARER="$BOB" --
plain_row "HOSTS entry + its bearer on remote http" betahost RESTACT_MCP_HOSTS="alphahost=$BASE,betahost=$OFF_BOX" RESTACT_MCP_BEARER_BETAHOST="$BOB" --
plain_row "HOST_URL on remote http under LISTEN" 192.0.2.1 RESTACT_MCP_HOST_URL="$OFF_BOX" RESTACT_MCP_LISTEN="127.0.0.1:$LISTEN_PORT" --
timeout 20 env "${CLEAN[@]}" "${BASE_ENV[@]}" RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_ALLOW_PLAINTEXT=maybe "$VBIN" mcp </dev/null >"$WORK/p.out" 2>"$WORK/p.err"
rc=$?
if [ "$rc" = 2 ] && [ ! -s "$WORK/p.out" ] && grep -q 'RESTACT_MCP_ALLOW_PLAINTEXT' "$WORK/p.err"; then ok "RESTACT_MCP_ALLOW_PLAINTEXT=maybe: refused, not ignored (exit 2, named)"
else bad "RESTACT_MCP_ALLOW_PLAINTEXT=maybe: wanted exit 2 naming the variable, got $rc: $(head -c 300 "$WORK/p.err")"; fi
# Controls: the opt-out starts the same bridge; loopback http with a token is no exposure.
start_listener RESTACT_MCP_HOST_URL="$OFF_BOX" RESTACT_MCP_BEARER="$BOB" RESTACT_MCP_ALLOW_PLAINTEXT=1 RESTACT_MCP_ALLOW_SHARED_LISTENER=1 -- \
  && ok "HOST_URL + BEARER on remote http + RESTACT_MCP_ALLOW_PLAINTEXT=1: the bridge starts" \
  || bad "the opt-out did not start the bridge: $(head -c 300 "$WORK/br.err")"
stop_listener
start_listener RESTACT_MCP_HOST_URL="$BASE" RESTACT_MCP_BEARER="$BOB" RESTACT_MCP_ALLOW_SHARED_LISTENER=1 -- \
  && ok "HOST_URL + BEARER on loopback http: the bridge starts" || bad "loopback http was refused: $(head -c 300 "$WORK/br.err")"
stop_listener

stop_host

# -- 9b. the built-in fallback (restact#713): an environment token goes only to a host someone chose --------
# With no --url, RESTACT_URL, context, RESTACT_MCP_HOST_URL or RESTACT_MCP_HOSTS the bridge falls back to
# http://127.0.0.1:8080, which another local process may hold. Neither RESTACT_TOKEN nor
# RESTACT_MCP_BEARER may be sent there; one hint line goes to stderr (never stdout, the stdio transport).
# The fallback address is fixed, so a recording sink binds 127.0.0.1:8080 for these rows. The rows run
# after m11's own host has stopped (a plain `make mcp-black-box` starts that host on :8080). A port held
# by another process is a SKIP locally and a failure when CI is set. Controls: a chosen host still
# receives each token.
if python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", 8080)) == 0 else 1)'; then
  holder="another process"
  [ "$RESTACT_TEST_PORT" = 8080 ] && holder="m11's own host (it did not release the port)"
  if [ -n "${CI:-}" ]; then
    bad "section 9b: 127.0.0.1:8080 is held by $holder; in CI the fallback must be observable"
  else
    echo "m11: SKIP section 9b: 127.0.0.1:8080 is held by $holder; the fallback cannot be observed"
  fi
else
  MCP_ARGS=()
  kill "$SINK_PID" 2>/dev/null; wait "$SINK_PID" 2>/dev/null; SINK_PID=""
  start_sink 8080 && ok "fallback sink listening on :8080" || bad "fallback sink did not start on :8080"
  for v in RESTACT_TOKEN RESTACT_MCP_BEARER; do
    : >"$SINK_LOG"
    mcp_start "${CLEAN[@]}" HOME="$HOMED" RESTACT_CONFIG="$WORK/no-such-config.toml" "$v=$BOB"
    init_body="$BODY"; init_err="$MCP_ERR"
    [ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
    held_err=$(cat "$MCP_STDERR_LOG" 2>/dev/null)
    mcp_stop; sink_rows
    [ "${SINK_HITS:-0}" -ge 1 ] && ok "fallback + $v: the bridge contacted the :8080 sink ($SINK_HITS request(s)); the intercept fired" || bad "fallback + $v: the :8080 sink was never contacted"
    if printf '%s' "$held_err" | grep -qF "$BOB"; then bad "fallback + $v: the token value leaked into stderr"
    else ok "fallback + $v: stderr does not carry the token value"; fi
    if printf '%s' "$held_err" | grep -q '^restact mcp: .*RESTACT_URL'; then ok "fallback + $v: the hint line starts with 'restact mcp: '"
    else bad "fallback + $v: no 'restact mcp: ' hint line naming RESTACT_URL: $(printf '%s' "$held_err" | head -c 300)"; fi
    if grep -qiE "authorization|$BOB" "$SINK_LOG"; then bad "fallback + $v: the token was sent to the built-in fallback: $(grep -i authorization "$SINK_LOG" | head -2)"
    else ok "fallback + $v: no Authorization reaches the built-in fallback"; fi
    if printf '%s' "$held_err" | grep -q "$v" && printf '%s' "$held_err" | grep -q 'RESTACT_URL'; then ok "fallback + $v: the stderr hint names $v and RESTACT_URL"
    else bad "fallback + $v: no stderr hint naming $v and RESTACT_URL: $(printf '%s' "$held_err" | head -c 300)"; fi
    if printf '%s' "$init_body" | jq -e 'type == "object" and .jsonrpc == "2.0"' >/dev/null 2>&1 && [ -z "$init_err" ]; then ok "fallback + $v: stdout carried a clean JSON-RPC initialize response (the run is anonymous, not a failure)"
    else bad "fallback + $v: stdout is not a clean initialize response: '$(printf '%s' "$init_body" | head -c 200)' $init_err"; fi
  done
  # Control: the user wrote 127.0.0.1:8080 out (RESTACT_MCP_HOST_URL), so RESTACT_MCP_BEARER is sent.
  : >"$SINK_LOG"
  mcp_start "${CLEAN[@]}" HOME="$HOMED" RESTACT_CONFIG="$WORK/no-such-config.toml" RESTACT_MCP_HOST_URL="http://127.0.0.1:8080" RESTACT_MCP_BEARER="$BOB"
  [ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
  mcp_stop; sink_rows
  [ "${SINK_HITS:-0}" -ge 1 ] && ok "control: RESTACT_MCP_HOST_URL=:8080 reached the sink ($SINK_HITS request(s))" || bad "control: RESTACT_MCP_HOST_URL=:8080 never contacted the sink"
  if grep -qi "^  authorization: Bearer $BOB\$" "$SINK_LOG"; then ok "control: a spelled-out :8080 host still receives RESTACT_MCP_BEARER"
  else bad "control: RESTACT_MCP_BEARER did not reach the chosen :8080 host: $(grep -i authorization "$SINK_LOG" | head -2)"; fi
  # Control: --url spelled out as :8080 receives RESTACT_TOKEN.
  : >"$SINK_LOG"
  MCP_ARGS=(--url "http://127.0.0.1:8080")
  mcp_start "${CLEAN[@]}" HOME="$HOMED" RESTACT_CONFIG="$WORK/no-such-config.toml" RESTACT_TOKEN="$BOB"
  [ -n "${MCP_PID:-}" ] && mcp_req tools/list '{}'
  mcp_stop; sink_rows
  if grep -qi "^  authorization: Bearer $BOB\$" "$SINK_LOG"; then ok "control: --url http://127.0.0.1:8080 still receives RESTACT_TOKEN"
  else bad "control: RESTACT_TOKEN did not reach the chosen --url :8080 host: $(grep -i authorization "$SINK_LOG" | head -2)"; fi
  kill "$SINK_PID" 2>/dev/null; wait "$SINK_PID" 2>/dev/null; SINK_PID=""
fi

summary
