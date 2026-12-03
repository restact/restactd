#!/usr/bin/env bash
# M17 - `restact mcp` on a grant context (restactd#1845). The bridge gets its bearer from the grant
# session: it exchanges for its own 15-minute token on demand, saves each rotated secret before
# using the token, and keeps working while a parallel `restact` command rotates the same secret.
# Against a real HS256 host with delegation on: grant create, then the bridge on that context lists
# verbs and runs a function; an action under the read-only grant is delegation-bound; a parallel
# CLI exchange rotates the secret while the bridge runs; after grant rm the next tool call says
# the grant is gone and names the command to run again.
#
# Ports: RESTACT_TEST_PORT (the host). Run it a second time with RESTACT_ISOLATION=process.
set -u
cd "$(dirname "$0")" || exit 1
# shellcheck source=SCRIPTDIR/lib.sh
. ./lib.sh

require_jq
require_host_bin
require_js_runner

test_host_kill_port
test_host_preflight

CLI_BIN="${RESTACT_BIN:-$REPO_ROOT/target/debug/restact}"
[ -x "$CLI_BIN" ] || { echo "restact binary missing at $CLI_BIN; build: cargo build -p restact"; exit 2; }
WORK="$(mktemp -d "${TMPDIR:-/tmp}/restact-m17.XXXXXX")"
CFGDIR="$WORK/cfg"; CFG="$CFGDIR/config.toml"; HOMED="$WORK/home"
mkdir -p "$HOMED"
cleanup_m17() { mcp_stop; stop_host; rm -rf "$WORK"; }
trap cleanup_m17 EXIT

ALICE=$(mint_sub alice)
CLEAN=(-u RESTACT_MCP_HOST_URL -u RESTACT_MCP_HOSTS -u RESTACT_MCP_BEARER -u RESTACT_URL -u RESTACT_CONTEXT -u RESTACT_TOKEN)
# allow: the suite checks the host's own delegation-bound answer, not the bridge's foreign-action scoping.
BASE_ENV=(HOME="$HOMED" RESTACT_CONFIG="$CFG" RESTACT_MCP_FOREIGN_ACTIONS=allow)

# cli <args...>: the real restact CLI against the private config (stdin: $STDIN_DATA).
cli() {
  printf '%s' "${STDIN_DATA-}" | env -i PATH="$PATH" HOME="$HOMED" RESTACT_CONFIG="$CFG" "$CLI_BIN" "$@" >"$WORK/cli.out" 2>"$WORK/cli.err"
}
call() { mcp_req tools/call "$(jq -nc --arg n "$1" --argjson a "$2" '{name:$n,arguments:$a}')"; }
refused_call() { printf '%s' "$BODY" | jq -e '(has("error")) or (.result.isError == true)' >/dev/null 2>&1; }
call_msg() { printf '%s' "$BODY" | jq -r '(.error.message // "") + " " + ([.result.content[]?.text] | join(" "))'; }
whoami_subject() {
  call invoke_verb '{"route":"ctx:whoami"}'
  printf '%s' "$BODY" | jq -r '.result.structuredContent.subject // "NONE"' 2>/dev/null
}
deploy_pub() { # <route> <kind> <source>
  curl -gs -o /dev/null -w '%{http_code}' -X POST -H 'content-type: text/javascript' -H "authorization: Bearer $ALICE" \
    --data-binary "$3" "$BASE/v1/modules?verb=$1&kind=$2&lang=text/javascript&wall_ms=30000&exec=public"
}

say "M17 - restact mcp on a grant context"
start_host RESTACT_IDENTITY_DISCLOSE_REAL=1 RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=implicit || exit 1
rc=$(deploy_pub ctx:whoami function 'function invoke() { return { subject: caller.isAnonymous() ? "anonymous" : caller.subject() }; }')
[ "$rc" = 201 ] && ok "seed ctx:whoami (201)" || bad "seed ctx:whoami ($rc)"
rc=$(deploy_pub ctx:poke action 'function invoke() { return "done"; }')
[ "$rc" = 201 ] && ok "seed ctx:poke (201)" || bad "seed ctx:poke ($rc)"

STDIN_DATA="$ALICE"$'\n' cli context add alice --url "$BASE" --token-stdin --use
[ $? -eq 0 ] && ok "context alice added" || bad "context add alice: $(cat "$WORK/cli.err")"
chmod 600 "$CFG" "$CFGDIR"/credentials.toml 2>/dev/null
STDIN_DATA=""
cli grant create agent
[ $? -eq 0 ] && ok "grant create agent" || bad "grant create agent: $(cat "$WORK/cli.err")"
chmod 600 "$CFG" 2>/dev/null

# -- 1. the bridge lists verbs and runs a function as the grantor ------------------------------------
MCP_ARGS=(--context agent)
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
if [ -z "$MCP_ERR" ]; then ok "the bridge starts on the grant context"
else bad "initialize ($MCP_ERR); stderr: $(head -c 300 "$MCP_STDERR_LOG" 2>/dev/null)"; fi
mcp_req tools/list '{}'
if printf '%s' "$BODY" | jq -e '[.result.tools[].name] | any(test("whoami"))' >/dev/null 2>&1; then
  ok "tools/list shows the whoami verb"
else bad "tools/list: $(printf '%s' "$BODY" | head -c 300)"; fi
got=$(whoami_subject)
[ "$got" = alice ] && ok "a function runs for the grantor (ctx:whoami answers alice)" || bad "ctx:whoami answered '$got'"

# -- 2. an action under the read-only grant is delegation-bound ---------------------------------------
call invoke_verb '{"route":"ctx:poke"}'
if refused_call && call_msg | grep -q "a delegation refused this call"; then
  ok "an action under the read-only grant is refused as delegation-bound"
else bad "action under a read-only grant: $BODY"; fi

# -- 3. a parallel CLI exchange rotates the secret while the bridge runs -----------------------------------
cli --context agent get ctx:whoami
[ $? -eq 0 ] && ok "a parallel restact --context agent get rotates the secret" || bad "parallel get: $(cat "$WORK/cli.err")"
got=$(whoami_subject)
[ "$got" = alice ] && ok "the running bridge keeps working" || bad "after the rotation ctx:whoami answered '$got'"
# A new bridge starts from the rotated secret on disk.
mcp_stop
MCP_ARGS=(--context agent)
mcp_start "${CLEAN[@]}" "${BASE_ENV[@]}"
got=$(whoami_subject)
[ "$got" = alice ] && ok "a new bridge uses the secret the CLI left" || bad "new bridge: ctx:whoami answered '$got'"
if grep -q "grant-secret\|access-token" "$MCP_STDERR_LOG" 2>/dev/null; then bad "the bridge's stderr names a secret"; else ok "the bridge's stderr names no secret"; fi

# -- 4. after grant rm the next call says the grant is gone ---------------------------------------------------
cli --context alice grant rm agent --yes
[ $? -eq 0 ] && ok "grant rm agent" || bad "grant rm: $(cat "$WORK/cli.err")"
call invoke_verb '{"route":"ctx:whoami"}'
if refused_call && call_msg | grep -q "restact grant create agent"; then
  ok "after grant rm the next tool call is an error naming `restact grant create agent`"
else bad "call after grant rm: $BODY"; fi
mcp_req ping '{}'
[ -z "$MCP_ERR" ] && ok "the bridge is still up" || bad "the bridge went away: $MCP_ERR"
mcp_stop
stop_host

summary
