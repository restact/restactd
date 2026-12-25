#!/usr/bin/env bash
# Shared black-box helpers for the `restact mcp` milestone suites: curl-assert idioms against a
# real REST:ACT host, plus an MCP-over-stdio layer, since the bridge's black box is a JSON-RPC
# bridge, not an HTTP host. A milestone script starts the reference host, seeds it via curl, then
# drives the bridge as an MCP client over a persistent bash coproc and asserts on the JSON-RPC
# traffic.
set -u

# The bridge is `restact mcp`, a subcommand of the restact CLI (cli/src/mcp/, see cli/CLAUDE.md);
# resolve the repo root from THIS file's own location (`${BASH_SOURCE[0]}`, not `$0`, since every
# suite `cd`s into cli/scripts/mcp/ before sourcing this file) so HOST_BIN/
# JS_RUNNER_WASM default correctly regardless of the caller's cwd.
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"

HOST_BIN="${HOST_BIN:-$REPO_ROOT/target/debug/restactd}"
# The restact CLI is a workspace member, so `cargo build -p restact` lands its binary in the
# shared WORKSPACE target/ (repo root). Suites launch it as `"$VBIN" mcp ...`.
VBIN="${VBIN:-$REPO_ROOT/target/debug/restact}"
# Extra `restact mcp` flags (--context, --url) for the next mcp_start; reset by mcp_stop.
MCP_ARGS=()
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080 (shared with scripts/).
. "$REPO_ROOT/scripts/lib/test-host.sh"
BASE="${BASE:-http://127.0.0.1:$RESTACT_TEST_PORT}"
SECRET="${SECRET:-mcp-test-secret-padding-to-32-bytes}"
# The shared QuickJS runner component (ADR-0024): optional at the host level, but every m0+
# suite here deploys JavaScript verbs, so require_js_runner gates on it up front.
JS_RUNNER_WASM="${JS_RUNNER_WASM:-$REPO_ROOT/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm}"

PASS=0
FAIL=0
SKIP=0
HOST_BOOTS=0
HOST_PID=""
DATA_DIR=""
RC=""
BODY=""

say() { printf '\n=== %s ===\n' "$1"; }
ok()  { PASS=$((PASS + 1)); printf '  ok   : %s\n' "$1"; }
bad() { FAIL=$((FAIL + 1)); printf '  FAIL : %s\n' "$1"; }

# --- build/tool probes: missing prerequisite -> exact hint, exit 2 (not a test failure) -------

require_jq() {
  command -v jq >/dev/null 2>&1 && return 0
  echo "jq not found; install: sudo apt install jq"
  exit 2
}

require_host_bin() {
  [ -x "$HOST_BIN" ] && return 0
  echo "restactd not built at $HOST_BIN; build: cargo build -p restactd"
  exit 2
}

require_js_runner() {
  [ -f "$JS_RUNNER_WASM" ] && return 0
  echo "js-runner wasm not built at $JS_RUNNER_WASM"
  echo "build it: bash scripts/build-js-runner.sh  # needs cargo-component + wasm32-wasip2 (run from the repo root)"
  exit 2
}

# --- base64url + JWT minting (portable across OpenSSL/LibreSSL) ------------------------------

b64url() { openssl base64 | tr -d '\n=' | tr '+/' '-_'; }

# mint <payload-json> -> an HS256 JWT signed with $SECRET.
mint() {
  local h p s
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "$1" | b64url)
  s=$(printf '%s.%s' "$h" "$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$s"
}

# mint_sub <subject> -> a token with a day's lifetime; the host refuses an HS256 token with no exp or one past its cap.
mint_sub() { mint "{\"sub\":\"$1\",\"exp\":$(( $(date +%s) + 86400 ))}"; }

# --- plain curl helpers against the REST:ACT host (seeding + direct HTTP assertions) ----------

# req <METHOD> <URL> [DATA] [BEARER] -> sets RC (status) and BODY.
req() {
  local m="$1" url="$2" data="${3:-}" bearer="${4:-}"
  local args=(-s -w $'\n%{http_code}' -X "$m" "$url")
  [ -n "$bearer" ] && args+=(-H "authorization: Bearer $bearer")
  [ -n "$data" ] && args+=(-H 'content-type: application/json' --data-binary "$data")
  local out
  out=$(curl "${args[@]}")
  RC="${out##*$'\n'}"
  BODY="${out%$'\n'*}"
}

is_2xx() { case "$RC" in 2??) return 0;; *) return 1;; esac; }

# deploy_js <route> <kind> <calls-csv|""> <bearer|""> <js-source> -> sets RC/BODY.
# POST /act/modules?verb=<route>&kind=<kind>&lang=text/javascript[&calls=<calls>]
deploy_js() {
  local route="$1" kind="$2" calls="$3" bearer="$4" src="$5"
  local url="$BASE/act/modules?verb=$route&kind=$kind&lang=text/javascript&wall_ms=30000"
  [ -n "$calls" ] && url="$url&calls=$calls"
  # -g (globoff) is required: without it curl treats {}/[] in the URL as its own glob syntax
  # and silently strips them, corrupting entity-bound routes like `docs/{id}:wordCount`.
  local args=(-gs -w $'\n%{http_code}' -X POST -H 'content-type: text/javascript' --data-binary "$src" "$url")
  [ -n "$bearer" ] && args+=(-H "authorization: Bearer $bearer")
  local out
  out=$(curl "${args[@]}")
  RC="${out##*$'\n'}"
  BODY="${out%$'\n'*}"
}

# --- host lifecycle (mktemp data dir, background, poll /healthz) -----------------------------

# start_host [ENV=VAL ...] -> launches restactd over a fresh temp data dir; every call boots a new host.
start_host() {
  [ -n "$HOST_PID" ] && force_stop_host
  # Fail loudly if an unrelated host is already holding $BASE: a bind failure would otherwise leave the
  # round running against that host's state.
  if curl -fsS "$BASE/healthz" >/dev/null 2>&1; then
    echo "stale host already answering $BASE/healthz before start_host; a previous round didn't stop cleanly"
    return 1
  fi
  HOST_BOOTS=$((HOST_BOOTS + 1))
  DATA_DIR=$(mktemp -d "${TMPDIR:-/tmp}/lib.XXXXXX")
  # `env` so caller-supplied `KEY=VALUE` operands (e.g. RESTACT_JWT_SECRET=... via "$@") are
  # parsed as environment assignments rather than as a command word.
  env \
    RESTACT_DATA_DIR="$DATA_DIR" \
    RESTACT_JS_RUNNER_WASM="$JS_RUNNER_WASM" \
    RESTACT_SEED_DIRS= \
    "$@" "$HOST_BIN" >"$DATA_DIR/host.log" 2>&1 &
  HOST_PID=$!
  for _ in $(seq 1 300); do
    curl -fsS "$BASE/healthz" >/dev/null 2>&1 && return 0
    sleep 0.05
  done
  echo "host failed to start; log:"
  cat "$DATA_DIR/host.log"
  return 1
}

# force_stop_host: always kill the host and wait until it exits and releases the port.
force_stop_host() {
  if [ -n "$HOST_PID" ]; then
    kill "$HOST_PID" 2>/dev/null || true
    wait "$HOST_PID" 2>/dev/null || true
    for _ in $(seq 1 100); do
      curl -fsS "$BASE/healthz" >/dev/null 2>&1 || break
      sleep 0.05
    done
  fi
  [ -n "$DATA_DIR" ] && rm -rf "$DATA_DIR"
  HOST_PID=""
  DATA_DIR=""
}

# stop_host: kill the host and wait until it exits and releases the port.
stop_host() { force_stop_host; }

# --- MCP-over-stdio client: one bridge session = one bash coproc -----------------------------
#
# The bridge speaks newline-delimited JSON-RPC 2.0 on stdin/stdout (stderr is free-form logs).
# A coproc keeps a single session alive across many assertions in one script, since later
# milestones need to observe a server-initiated notification mid-session (e.g.
# notifications/tools/list_changed after a deploy). jq is the only JSON tool used here — never
# sed/grep against JSON-RPC payloads.

MCP_ID=0
# Read by callers after mcp_start/mcp_req (the JSON-RPC .error, or "timeout"); never read inside
# this file itself, so it looks unused to a per-file shellcheck pass.
# shellcheck disable=SC2034
MCP_ERR=""
MCP_STDERR_LOG=""
NOTIFS=()

# mcp_start [ENV=VAL ...] -> launches the bridge, performs the initialize/initialized handshake.
# Sets BODY to the initialize response and MCP_ERR to its .error (if any).
mcp_start() {
  MCP_STDERR_LOG=$(mktemp "${TMPDIR:-/tmp}/lib.XXXXXX")
  MCP_ID=0
  NOTIFS=()
  coproc MCP { env "$@" "$VBIN" mcp ${MCP_ARGS[@]+"${MCP_ARGS[@]}"} 2>>"$MCP_STDERR_LOG"; }
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"restact-mcp-blackbox","version":"0.0.0"}}}' \
    >&"${MCP[1]}"
  local line
  if ! read -r -t 10 -u "${MCP[0]}" line; then
    BODY=""
    MCP_ERR="timeout"
    # Say why, once: a bridge that exits at startup (a missing subcommand, a refused config) otherwise
    # shows up only as a wall of unexplained assertion failures.
    echo "restact mcp gave no initialize response; its stderr: $(head -c 300 "$MCP_STDERR_LOG" 2>/dev/null)" >&2
    return 1
  fi
  BODY="$line"
  if printf '%s' "$line" | jq -e 'has("error")' >/dev/null 2>&1; then
    MCP_ERR=$(printf '%s' "$line" | jq -c '.error')
  else
    MCP_ERR=""
  fi
  printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}' >&"${MCP[1]}"
}

# mcp_req <method> <params-json> -> sends a request on the live session, blocks for its
# response (matched by id; any notification seen in between is queued in NOTIFS). Sets BODY to
# the raw response line and MCP_ERR to its .error (empty when absent). Timeout -> BODY empty,
# MCP_ERR="timeout".
mcp_req() {
  local method="$1" params="$2"
  # The bridge process is gone (bash unsets MCP_PID when the coproc is reaped): a counted failure
  # for the caller's assertion, not an unbound-variable abort of the whole suite.
  if [ -z "${MCP_PID:-}" ]; then BODY=""; MCP_ERR="timeout"; return 1; fi
  MCP_ID=$((MCP_ID + 1))
  local req_json
  req_json=$(jq -nc --argjson id "$MCP_ID" --arg method "$method" --argjson params "$params" \
    '{jsonrpc:"2.0",id:$id,method:$method,params:$params}')
  printf '%s\n' "$req_json" >&"${MCP[1]}"
  local line lid
  while true; do
    if ! read -r -t 10 -u "${MCP[0]}" line; then
      BODY=""
      MCP_ERR="timeout"
      return 1
    fi
    lid=$(printf '%s' "$line" | jq -r 'if has("id") and (.id != null) then (.id | tostring) else "" end' 2>/dev/null)
    if [ -z "$lid" ]; then
      NOTIFS+=("$line")
      continue
    fi
    if [ "$lid" = "$MCP_ID" ]; then
      BODY="$line"
      break
    fi
    # A response for some other id shouldn't happen in this synchronous request/response
    # pattern; stash it rather than dropping it and keep waiting for ours.
    NOTIFS+=("$line")
  done
  if printf '%s' "$BODY" | jq -e 'has("error")' >/dev/null 2>&1; then
    MCP_ERR=$(printf '%s' "$BODY" | jq -c '.error')
  else
    # The file-level disable above only covers the declaration site; shellcheck's per-function
    # data flow analysis doesn't see this assignment as "used" because MCP_ERR is read by
    # callers in a different function/file, so repeat the directive here.
    # shellcheck disable=SC2034
    MCP_ERR=""
  fi
}

# mcp_wait_notification <method> [secs=5] -> 0 if a notification with that method has already
# been queued in NOTIFS, or arrives on the coproc within the deadline; 1 otherwise.
mcp_wait_notification() {
  local method="$1" secs="${2:-5}"
  local n
  [ -n "${MCP_PID:-}" ] || return 1   # the bridge process is gone
  for n in "${NOTIFS[@]}"; do
    if printf '%s' "$n" | jq -e --arg m "$method" '.method == $m' >/dev/null 2>&1; then
      return 0
    fi
  done
  local deadline=$(( $(mono_s) + secs )) line
  while [ "$(mono_s)" -lt "$deadline" ]; do
    if read -r -t 1 -u "${MCP[0]}" line; then
      NOTIFS+=("$line")
      if printf '%s' "$line" | jq -e --arg m "$method" '.method == $m' >/dev/null 2>&1; then
        return 0
      fi
    fi
  done
  return 1
}

mcp_stop() {
  # Capture the pid and both descriptors first: bash unsets MCP_PID and MCP when it reaps the bridge,
  # which can happen between any two lines below (a `set -u` abort).
  local pid="${MCP_PID:-}" out="${MCP[0]:-}" in="${MCP[1]:-}"
  if [ -n "$pid" ]; then
    [ -n "$in" ] && { eval "exec $in>&-" 2>/dev/null || true; }
    [ -n "$out" ] && { eval "exec $out<&-" 2>/dev/null || true; }
    kill "$pid" 2>/dev/null
    wait "$pid" 2>/dev/null
  fi
  MCP_PID=""
  MCP_ARGS=()
  [ -n "$MCP_STDERR_LOG" ] && rm -f "$MCP_STDERR_LOG"
  MCP_STDERR_LOG=""
}

# refusal_text -> the JSON-RPC error message plus every tool-result text of BODY.
refusal_text() { printf '%s' "$BODY" | jq -r '(.error.message // "") + " " + ([.result.content[]?.text] | join(" "))'; }

# refused_as <tool|params> <ERE> -> 0 only when BODY is that KIND of refusal (a tool result with
# isError, or a JSON-RPC -32602 invalid-params error) AND its text matches the expected wording, so a
# protocol error (-32601, -32603) or an unrelated refusal can never satisfy a row.
refused_as() {
  local kind="$1" re="$2" expr
  case "$kind" in
    tool) expr='.result.isError == true' ;;
    params) expr='.error.code == -32602' ;;
    *) return 2 ;;
  esac
  printf '%s' "$BODY" | jq -e "$expr" >/dev/null 2>&1 || return 1
  refusal_text | grep -Eiq -- "$re"
}

# result_ok -> 0 when BODY is a tool result that is not an error.
result_ok() { printf '%s' "$BODY" | jq -e '(.result | type) == "object" and .result.isError != true' >/dev/null 2>&1; }

# skip <why> -> counts a row the host's advertised features make inapplicable. Under CI (CI set) the
# reference host advertises everything these suites exercise, so a skip is a failure there.
skip() {
  if [ -n "${CI:-}" ]; then bad "skipped under CI: $1"; return 0; fi
  SKIP=$((SKIP + 1)); printf '  skip : %s\n' "$1"
}

# section_done <name> -> a section calls this when it ran to its end; summary requires every name in
# MCP_SECTIONS, so a section that aborted or never ran fails the suite.
MCP_DONE=" "
section_done() { MCP_DONE="$MCP_DONE$1 "; }

# summary: MCP_SECTIONS lists the sections that must have finished and MCP_EXPECT_ROWS is the suite's
# exact count of ok + FAIL rows, so a silently missing or extra row changes the total and fails.
summary() {
  printf '\n--- %d passed, %d failed, %d skipped (%d host boots) ---\n' "$PASS" "$FAIL" "$SKIP" "$HOST_BOOTS"
  local s missing=""
  for s in ${MCP_SECTIONS:-}; do
    case "$MCP_DONE" in *" $s "*) ;; *) missing="$missing $s" ;; esac
  done
  if [ -n "$missing" ]; then
    printf 'FAIL : sections that did not finish:%s\n' "$missing"
    return 1
  fi
  # A host that lacks a feature runs fewer rows by design (and CI turns a skip into a failure), so the exact
  # total binds only when nothing was skipped.
  if [ -n "${MCP_EXPECT_ROWS:-}" ] && [ "$SKIP" -eq 0 ] && [ $((PASS + FAIL)) -ne "$MCP_EXPECT_ROWS" ]; then
    printf 'FAIL : %d rows ran, the suite commits exactly %d (a section did not run or a row changed)\n' "$((PASS + FAIL))" "$MCP_EXPECT_ROWS"
    return 1
  fi
  [ "$FAIL" -eq 0 ]
}

# Belt-and-suspenders cleanup: any suite that sources this lib gets both the coproc and the
# host torn down on exit, even if it dies partway through (a failed assertion, a stray `exit`).
trap 'mcp_stop; force_stop_host' EXIT
