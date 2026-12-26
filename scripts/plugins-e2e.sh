#!/usr/bin/env bash
# plugins-e2e.sh — exercise the agent-plugin helper scripts (plugins/) end-to-end
# against a locally built host, so the skills stay EXECUTABLY honest: if the wire
# surface changes, this suite breaks before a user's agent does.
#
# Drives the `restact` CLI (discover/deploy/call), `restactd token mint`, and the shipped
# plugin scripts (verify/preflight)
# plus the Codex/Cursor installer's lock semantics, plus (M5) the restact-client
# plugin's bundled MCP bridge: builds `restact`, runs
# plugins/restact-client/mcp/restact-bootstrap.sh with RESTACT_MCP_BOOTSTRAP_BIN
# pointing at it (the same short-circuit a dev checkout or CI would use), plus
# a download path served from a local file:// fixture through
# RESTACT_MCP_RELEASE_BASE_URL (no network; those cells run `--version` through the
# bootstrap rather than a full MCP session), and drives the bridge as an MCP client over stdio, once
# with a bearer and once on a read-only grant context (RESTACT_CONTEXT).
# Starts its own host with auth ON (HS256) and RESTACT_OBJECT_BINDING=strict —
# the pickiest client-visible mode.
#
# RESTACT_PLUGINS_E2E_NO_BUILD=1 skips the cargo build and uses the binaries already in target/debug
# (CI's suites lane: its warmup builds them, and a build here would swap restactd under the other lanes).
#
# Prereqs: the host + restact build (cargo), the JS runner TCB exists
# (scripts/build-js-runner.sh) — the deploy tests upload text/javascript — and
# jq is on PATH for the MCP JSON-RPC assertions.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 1

. ./scripts/lib/test-host.sh   # cwd is the repo root here (cd above)
test_host_seed_default   # verify-discovery must validate a populated discovery document, not an empty host's
test_host_preflight
B="${RESTACT_BASE:-http://127.0.0.1:$RESTACT_TEST_PORT}"
RESTACT="$ROOT/target/debug/restact"
RESTACTD="$ROOT/target/debug/restactd"
export RESTACT_URL="$B"
unset RESTACT_TOKEN RESTACT_CONTEXT
SECRET="plugins-e2e-secret-padding-to-32-bytes"
CLIENT="$ROOT/plugins/restact-client/skills"
BUILDER="$ROOT/plugins/restact-builder/skills"
JS_RUNNER="${RESTACT_JS_RUNNER_WASM:-$ROOT/examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm}"

PASS=0
FAIL=0
ok()  { PASS=$((PASS + 1)); printf '  ok   : %s\n' "$1"; }
bad() { FAIL=$((FAIL + 1)); printf '  FAIL : %s\n' "$1"; }
say() { printf '\n=== %s ===\n' "$1"; }

[ -f "$JS_RUNNER" ] || {
  echo "missing JS runner ($JS_RUNNER) — run: scripts/build-js-runner.sh" >&2
  exit 1
}
command -v jq >/dev/null 2>&1 || {
  echo "jq not found; install: sudo apt install jq  (needed for the MCP bridge phase)" >&2
  exit 1
}

say "build + start host (HS256 auth, strict object binding)"
if [ -z "${RESTACT_PLUGINS_E2E_NO_BUILD:-}" ]; then
  cargo build -p restactd -p restact || exit 1
fi
for bin in "$RESTACTD" "$RESTACT"; do
  [ -x "$bin" ] || { echo "missing $bin (build it, or unset RESTACT_PLUGINS_E2E_NO_BUILD)" >&2; exit 1; }
done
DATA_DIR="$(mktemp -d "${TMPDIR:-/tmp}/plugins-e2e.XXXXXX")"
# A base document (ADR-0055) that describes e2e:hello's response: the generated document alone gives a
# verb that declares no schema a placeholder, from which the bridge takes no outputSchema.
jq -n '{openapi: "3.1.0", info: {title: "e2e", version: "1"}, paths: {"/act/e2e:hello": {get: {responses: {"200":
  {description: "ok", content: {"application/json": {schema:
    {type: "object", properties: {advertised: {type: "string"}}}}}}}}}}}' >"$DATA_DIR/openapi-base.json"
env RESTACT_JWT_SECRET="$SECRET" \
    RESTACT_OBJECT_BINDING=strict \
    RESTACT_DATA_DIR="$DATA_DIR" \
    RESTACT_OPENAPI_SPEC="$DATA_DIR/openapi-base.json" \
    RESTACT_JS_RUNNER_WASM="$JS_RUNNER" \
    ./target/debug/restactd >"$DATA_DIR/host.log" 2>&1 &
HOST_PID=$!
cleanup() {
  if [ -n "${MCP_SRV_PID:-}" ]; then
    kill "$MCP_SRV_PID" 2>/dev/null
    wait "$MCP_SRV_PID" 2>/dev/null
  fi
  kill "$HOST_PID" 2>/dev/null
  wait "$HOST_PID" 2>/dev/null
  rm -rf "$DATA_DIR" "$TMPPROJ" "${BS_DIR:-}"
}
TMPPROJ=""
trap cleanup EXIT
# A cold DEBUG host compiles the JS runner component at startup — sub-second on
# a warm local machine, minutes on a CI runner (same ceiling as spike-smoke.sh).
started=""
for _ in $(seq 1 3000); do
  curl -fsS "$B/healthz" >/dev/null 2>&1 && { started=1; break; }
  sleep 0.1
done
[ -n "$started" ] || { echo "host did not start within 300s; log follows:"; cat "$DATA_DIR/host.log"; exit 1; }
ok "host up at $B"

say "restact-http-basics: restact discover"
if out="$("$RESTACT" discover)"; then
  case "$out" in
    *data-plane*) ok "discover lists the data-plane feature" ;;
    *) bad "discover output lacks data-plane: $out" ;;
  esac
  case "$out" in
    *text/javascript*) ok "discover lists text/javascript" ;;
    *) bad "discover output lacks text/javascript" ;;
  esac
else
  bad "restact discover failed"
fi

say "restact-http-basics: verify-discovery.sh (vendored schema)"
"$CLIENT/restact-http-basics/scripts/verify-discovery.sh" "$B"
rc=$?
if [ "$rc" -eq 0 ]; then ok "live discovery validates against the vendored x-restact schema"
elif [ "$rc" -eq 2 ]; then ok "verify-discovery gracefully skipped (jsonschema not installed)"
else bad "verify-discovery reported an INVALID discovery document"; fi

say "restact-build-application: preflight.sh"
if "$BUILDER/restact-build-application/scripts/preflight.sh" "$B" \
     --require data-plane --require code-management --require-lang text/javascript >/dev/null; then
  ok "preflight passes on advertised features"
else
  bad "preflight failed on features the host advertises"
fi
if "$BUILDER/restact-build-application/scripts/preflight.sh" "$B" \
     --require no-such-feature >/dev/null 2>&1; then
  bad "preflight passed on a feature the host does not advertise"
else
  ok "preflight fails fast on a missing feature"
fi

say "restact-auth-tokens: restactd token mint"
TOKEN="$(RESTACT_JWT_SECRET="$SECRET" "$RESTACTD" token mint --sub e2e --role tester)"
case "$TOKEN" in
  *.*.*) ok "minted an HS256 JWT" ;;
  *) bad "mint output does not look like a JWT: $TOKEN" ;;
esac

say "strict binding: object first, then deploy"
code="$(curl -gs -o /dev/null -w '%{http_code}' -X PUT -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $TOKEN" --data-binary '{"name":"e2e"}' "$B/act/e2e")"
if [ "$code" = 201 ]; then ok "PUT /act/e2e creates the object ($code)"; else bad "PUT /act/e2e -> $code (a first PUT creates: 201)"; fi

TPL="$CLIENT/restact-publish-verbs/references/templates"
# deploy VERB FILE [flags]: restact deploy, token from $TOKEN unless the caller clears it
deploy() { local verb="$1" file="$2"; shift 2; "$RESTACT" deploy --verb "$verb" "$file" "$@"; }

if RESTACT_TOKEN="$TOKEN" deploy e2e:hello "$TPL/hello.js" --kind function --wall-ms 30000 >/dev/null; then
  ok "deployed e2e:hello (function, text/javascript)"
else
  bad "deploy of e2e:hello failed"
fi
out="$(RESTACT_TOKEN="$TOKEN" "$RESTACT" call e2e:hello --query input=world 2>/dev/null)"
case "$out" in
  *"Hello, world"*) ok "invoke e2e:hello -> $out" ;;
  *) bad "invoke e2e:hello returned: $out" ;;
esac

say "shared library: restact deploy --lib"
printf 'function greet(n) { return "Hi, " + n + "!"; }\n' >"$DATA_DIR/_lib.js"
printf 'function invoke(input) { return greet(input && input.length ? input : "lib"); }\n' >"$DATA_DIR/uselib.js"
if RESTACT_TOKEN="$TOKEN" deploy e2e:uselib "$DATA_DIR/uselib.js" --lib "$DATA_DIR/_lib.js" --kind function >/dev/null 2>&1; then
  ok "deployed e2e:uselib with --lib"
else
  bad "deploy of e2e:uselib with --lib failed"
fi
out="$(RESTACT_TOKEN="$TOKEN" "$RESTACT" call e2e:uselib --query input=world 2>/dev/null)"
case "$out" in
  *"Hi, world!"*) ok "invoke e2e:uselib -> $out (the lib was prepended)" ;;
  *) bad "invoke e2e:uselib returned: $out" ;;
esac

say "action verb with object state (counter template)"
if RESTACT_TOKEN="$TOKEN" deploy e2e:count "$TPL/counter.js" --kind action --wall-ms 30000 >/dev/null; then
  ok "deployed e2e:count (action)"
else
  bad "deploy of e2e:count failed"
fi
one="$(RESTACT_TOKEN="$TOKEN" "$RESTACT" call e2e:count --post 2>/dev/null)"
two="$(RESTACT_TOKEN="$TOKEN" "$RESTACT" call e2e:count --post 2>/dev/null)"
case "$one" in *'"count":1'*) ok "first POST -> $one" ;; *) bad "first POST -> $one" ;; esac
case "$two" in *'"count":2'*) ok "second POST -> $two" ;; *) bad "second POST -> $two" ;; esac

say "restact MCP bridge (restact mcp): bootstrap script + stdio JSON-RPC round-trip"
MCP_BIN="$ROOT/target/debug/restact"
BOOTSTRAP="$ROOT/plugins/restact-client/mcp/restact-bootstrap.sh"
MCP_STDERR_LOG="$DATA_DIR/mcp-stderr.log"

if [ -x "$MCP_BIN" ]; then
  ok "restact built at $MCP_BIN"
else
  bad "restact not built at $MCP_BIN"
fi

# RESTACT_MCP_BOOTSTRAP_BIN short-circuits the bootstrap straight to our locally
# built binary — no GitHub download, no cargo fallback — the same override a
# dev checkout or CI would use. The bootstrap `exec`s it, so this coproc's
# stdout is the bridge's OWN stdout: any stray banner text from the bootstrap
# script itself before the exec would show up as the first (non-JSON-RPC)
# line here.
coproc MCP {
  env RESTACT_MCP_BOOTSTRAP_BIN="$MCP_BIN" \
      RESTACT_MCP_HOST_URL="$B" \
      RESTACT_MCP_BEARER="$TOKEN" \
      "$BOOTSTRAP" mcp 2>"$MCP_STDERR_LOG"
}
# bash's coproc machinery owns MCP_PID and UNSETS it when the coprocess
# terminates — under `set -u` a bare "$MCP_PID" in teardown then aborts the
# whole suite (seen in CI when the bridge exited during the idle purity read).
# Keep our own copy that survives the coprocess.
MCP_SRV_PID=$!

printf '%s\n' \
  '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"plugins-e2e","version":"0.0.0"}}}' \
  >&"${MCP[1]}"

if read -r -t 10 -u "${MCP[0]}" init_line; then
  if printf '%s' "$init_line" | jq -e '.jsonrpc == "2.0" and .id == 0 and has("result")' >/dev/null 2>&1; then
    ok "bootstrap: initialize round-trips via the RESTACT_MCP_BOOTSTRAP_BIN short-circuit"
  else
    bad "bootstrap: initialize response is not clean JSON-RPC (stdout purity or protocol violation): $init_line"
  fi
else
  bad "bootstrap: initialize timed out"
fi
printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}' >&"${MCP[1]}"

printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' >&"${MCP[1]}"
if read -r -t 10 -u "${MCP[0]}" tools_line; then
  if printf '%s' "$tools_line" | jq -e '.jsonrpc == "2.0" and .id == 1 and has("result")' >/dev/null 2>&1; then
    ok "bootstrap: tools/list round-trips as protocol-pure JSON-RPC"
  else
    bad "bootstrap: tools/list response is not clean JSON-RPC: $tools_line"
  fi
  # The route deployed above (e2e:hello, a text/javascript function) must show
  # up as an MCP tool named by the bridge's `:` -> `__` route encoding.
  if printf '%s' "$tools_line" | jq -e '.result.tools[] | select(.name=="e2e__hello")' >/dev/null 2>&1; then
    ok "bootstrap: deployed verb e2e:hello appears as MCP tool e2e__hello"
  else
    bad "bootstrap: e2e__hello missing from tools/list: $tools_line"
  fi
  # Enrichment from the document the host advertises (ADR-0054; no RESTACT_MCP_OPENAPI here): only the
  # base document above has the `advertised` property.
  if printf '%s' "$tools_line" | jq -e '(.result.tools[] | select(.name=="e2e__hello")) | .outputSchema.properties.advertised.type == "string"' >/dev/null 2>&1; then
    ok "bootstrap: e2e__hello tool schema is enriched from the host's advertised /openapi.json"
  else
    bad "bootstrap: e2e__hello should be enriched from /openapi.json (no outputSchema from the base document): $tools_line"
  fi
  # M7: the data-plane built-in tools (list_objects/get_object/put_object/
  # delete_object) are always in the catalog by default (RESTACT_MCP_ALLOW_DATA_WRITES
  # unset here) — assert the two reads appear, mirroring this phase's existing
  # e2e__hello presence check.
  if printf '%s' "$tools_line" | jq -e '.result.tools[] | select(.name=="list_objects")' >/dev/null 2>&1; then
    ok "bootstrap: list_objects (M7 data-plane built-in) appears in tools/list"
  else
    bad "bootstrap: list_objects missing from tools/list: $tools_line"
  fi
  if printf '%s' "$tools_line" | jq -e '.result.tools[] | select(.name=="get_object")' >/dev/null 2>&1; then
    ok "bootstrap: get_object (M7 data-plane built-in) appears in tools/list"
  else
    bad "bootstrap: get_object missing from tools/list: $tools_line"
  fi
else
  bad "bootstrap: tools/list timed out"
fi

# stdout purity: nothing on the bootstrap's stdout stream besides the two
# JSON-RPC lines we already read above (a banner or diagnostic line would have
# shown up as, or ahead of, one of those reads and failed the assertions
# above; this double-checks no additional stray output followed).
if read -r -t 1 -u "${MCP[0]}" stray_line; then
  bad "bootstrap: unexpected extra stdout line (protocol purity violation): $stray_line"
else
  ok "bootstrap: no stray non-JSON-RPC output on stdout"
fi

if [ -n "${MCP_SRV_PID:-}" ]; then
  kill "$MCP_SRV_PID" 2>/dev/null
  wait "$MCP_SRV_PID" 2>/dev/null
fi
MCP_SRV_PID=""
if [ -s "$MCP_STDERR_LOG" ]; then
  ok "bootstrap: diagnostics went to stderr, not stdout ($(wc -l <"$MCP_STDERR_LOG" | tr -d ' ') line(s))"
fi

# --- the bridge on a grant context --------------------------------------------
# What a user of the plugin does (plugins/restact-client/README.md): create a read-only grant, then
# start the bundled bridge with RESTACT_CONTEXT naming it and no host URL or bearer variable.
say "restact MCP bridge on a grant context (RESTACT_CONTEXT, read-only)"
# On macOS the grant's secret goes to the login keychain, which is found through the real HOME.
if [ "$(uname -s)" = Darwin ]; then
  echo "  skipped on macOS: scripts/mac-grant-check.sh covers grants there"
else
  GCFG="$DATA_DIR/grant-cfg"
  GMCP_STDERR_LOG="$DATA_DIR/grant-mcp-stderr.log"
  mkdir -p "$GCFG/home"
  # gcli ARGS...: restact with its own config file and none of this suite's variables.
  gcli() { env -i PATH="$PATH" HOME="$GCFG/home" RESTACT_CONFIG="$GCFG/config.toml" "$RESTACT" "$@" 2>"$GCFG/cli.err"; }

  # actor() is "delegated" only while a delegation bounds the call.
  printf 'function invoke() { return "actor=" + (caller.actor() || "none"); }\n' >"$DATA_DIR/actor.js"
  if RESTACT_TOKEN="$TOKEN" deploy e2e:actor "$DATA_DIR/actor.js" --kind function --wall-ms 30000 >/dev/null; then
    ok "deployed e2e:actor (function)"
  else
    bad "deploy of e2e:actor failed"
  fi
  out="$(RESTACT_TOKEN="$TOKEN" "$RESTACT" call e2e:actor 2>/dev/null)"
  case "$out" in
    *actor=none*) ok "control: with the user's own token the call runs under no grant" ;;
    *) bad "control: e2e:actor with the user's own token returned: $out" ;;
  esac

  if printf '%s\n' "$TOKEN" | gcli context add owner --url "$B" --token-stdin --use >/dev/null; then
    ok "context owner holds the user's token"
  else
    bad "restact context add failed: $(head -c 300 "$GCFG/cli.err")"
  fi
  if gcli grant create agent </dev/null >/dev/null; then
    ok "restact grant create agent (read-only)"
  else
    bad "restact grant create agent failed: $(head -c 300 "$GCFG/cli.err")"
  fi

  coproc GMCP {
    env -i PATH="$PATH" HOME="$GCFG/home" TMPDIR="${TMPDIR:-/tmp}" \
        RESTACT_MCP_BOOTSTRAP_BIN="$MCP_BIN" \
        RESTACT_CONFIG="$GCFG/config.toml" \
        RESTACT_CONTEXT=agent \
        "$BOOTSTRAP" mcp 2>"$GMCP_STDERR_LOG"
  }
  MCP_SRV_PID=$!
  # Copies, since bash unsets GMCP when the bridge exits; empty when it already has.
  GIN="${GMCP[1]:-}"
  GOUT="${GMCP[0]:-}"

  # gmcp ID METHOD PARAMS: one request; GREPLY is the reply with that id, empty when none came.
  gmcp() {
    local line
    GREPLY=""
    printf '{"jsonrpc":"2.0","id":%s,"method":"%s","params":%s}\n' "$1" "$2" "$3" >&"$GIN" || return
    while read -r -t 60 -u "$GOUT" line; do
      if printf '%s' "$line" | jq -e --argjson id "$1" '.id == $id' >/dev/null 2>&1; then
        GREPLY="$line"
        return
      fi
    done
  }
  # greply_is JQ_FILTER: the last reply satisfies it.
  greply_is() { [ -n "$GREPLY" ] && printf '%s' "$GREPLY" | jq -e "$1" >/dev/null 2>&1; }

  trap '' PIPE   # a bridge that exits early must fail the rows below, not end the suite
  gmcp 0 initialize '{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"plugins-e2e","version":"0.0.0"}}'
  if greply_is 'has("result")'; then
    ok "grant context: the bundled bridge starts from RESTACT_CONTEXT alone"
  else
    bad "grant context: initialize failed: $GREPLY; stderr: $(head -c 300 "$GMCP_STDERR_LOG")"
  fi
  printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}' >&"$GIN"

  gmcp 1 tools/call '{"name":"e2e__actor","arguments":{}}'
  if greply_is '.result.isError != true and ([.result.content[]?.text] | join(" ") | contains("actor=delegated"))'; then
    ok "grant context: a tool call runs under the grant (actor=delegated)"
  else
    bad "grant context: e2e__actor did not run under the grant: $GREPLY"
  fi

  gmcp 2 tools/call '{"name":"put_object","arguments":{"path":"e2e/refused","value":{"a":1}}}'
  if greply_is '.result.isError == true and ([.result.content[]?.text] | join(" ") | contains("delegation-bound"))'; then
    ok "grant context: put_object is refused as delegation-bound"
    code="$(curl -gs -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $TOKEN" "$B/act/e2e/refused")"
    if [ "$code" = 404 ]; then ok "grant context: the refused write stored nothing"; else bad "grant context: GET /act/e2e/refused -> $code (want 404)"; fi
  else
    bad "grant context: put_object under a read-only grant: $GREPLY"
  fi

  if [ -n "${MCP_SRV_PID:-}" ]; then
    kill "$MCP_SRV_PID" 2>/dev/null
    wait "$MCP_SRV_PID" 2>/dev/null
  fi
  MCP_SRV_PID=""
  trap - PIPE
fi

# --- bootstrap public release download (#930) --------------------------------
# The pinned release is public: with no gh and no token the bootstrap must still
# fetch it with an unauthenticated curl of
# $RESTACT_MCP_RELEASE_BASE_URL/<tag>/<asset> (default
# https://github.com/<repo>/releases/download), verified against the pinned
# sha256. A local file:// fixture stands in for GitHub; nothing here touches the
# network. The cells run `--version` through the copied bootstrap rather than a
# full MCP session: the binary it execs is what is under test.
say "bootstrap: public release download (file:// fixture, no gh, no token, no cargo)"
BS_TARGET=""
case "$(uname -s)/$(uname -m)" in
  Linux/x86_64) BS_TARGET="x86_64-unknown-linux-gnu" ;;
  Linux/aarch64) BS_TARGET="aarch64-unknown-linux-gnu" ;;
  Darwin/arm64) BS_TARGET="aarch64-apple-darwin" ;;
esac
if [ -z "$BS_TARGET" ] || [ ! -x "$MCP_BIN" ]; then
  echo "  skip : no pinned release target for this platform (or restact unbuilt)"
else
  BS_TAG="v0.0.0-e2e"
  BS_ASSET="restact-$BS_TAG-$BS_TARGET.tar.gz"
  BS_DIR="$(mktemp -d "${TMPDIR:-/tmp}/bootstrap-dl.XXXXXX")"
  mkdir -p "$BS_DIR/script" "$BS_DIR/fixture/$BS_TAG" "$BS_DIR/pkg/restact-$BS_TAG-$BS_TARGET/bin" "$BS_DIR/path"
  cp "$BOOTSTRAP" "$BS_DIR/script/restact-bootstrap.sh"
  cp "$MCP_BIN" "$BS_DIR/pkg/restact-$BS_TAG-$BS_TARGET/bin/restact"
  tar -czf "$BS_DIR/fixture/$BS_TAG/$BS_ASSET" -C "$BS_DIR/pkg" "restact-$BS_TAG-$BS_TARGET"
  rm -rf "$BS_DIR/pkg"
  BS_SHA="$(sha256sum "$BS_DIR/fixture/$BS_TAG/$BS_ASSET" | awk '{print $1}')"
  BS_SHA_VAR="SHA256_$(printf '%s' "$BS_TARGET" | tr 'a-z-' 'A-Z_')"
  # Only the tools the script needs: no gh, no cargo, no jq, no python3.
  for t in bash env curl tar gzip sed find sha256sum shasum uname mkdir rm mv chmod mktemp head awk tr dirname cat sysctl; do
    p="$(command -v "$t" 2>/dev/null)" && [ -x "$p" ] && ln -s "$p" "$BS_DIR/path/$t"
  done
  # bs_run <pins-sha> <base-url> <cache-dir> <out> <err> — the copied bootstrap, `--version`.
  bs_run() {
    printf 'RESTACT_MCP_RELEASE_TAG="%s"\n%s="%s"\n' "$BS_TAG" "$BS_SHA_VAR" "$1" >"$BS_DIR/script/restact-pins.env"
    env -i HOME="$BS_DIR/home" PATH="$BS_DIR/path" TMPDIR="$BS_DIR" \
        XDG_CACHE_HOME="$3" RESTACT_MCP_RELEASE_BASE_URL="$2" \
        "$BS_DIR/script/restact-bootstrap.sh" --version >"$4" 2>"$5"
  }
  BS_WANT="$("$MCP_BIN" --version)"
  BS_CACHE="$BS_DIR/cache"
  BS_BIN="$BS_CACHE/restact/restact/$BS_TAG/restact-$BS_TAG-$BS_TARGET/bin/restact"

  # Cell 1: no gh, no token -> the unauthenticated public download.
  if bs_run "$BS_SHA" "file://$BS_DIR/fixture" "$BS_CACHE" "$BS_DIR/c1.out" "$BS_DIR/c1.err"; then
    ok "public download: bootstrap exits 0 with no gh, no token and no cargo"
  else
    bad "public download: bootstrap failed with no gh/token/cargo: $(tail -n 3 "$BS_DIR/c1.err" | tr '\n' '|')"
  fi
  if [ "$(cat "$BS_DIR/c1.out")" = "$BS_WANT" ]; then
    ok "public download: the downloaded release binary ran (--version matches)"
  else
    bad "public download: stdout is not the release binary's --version: $(cat "$BS_DIR/c1.out")"
  fi
  if grep -q "$BS_DIR/fixture/$BS_TAG/$BS_ASSET" "$BS_DIR/c1.err"; then
    ok "public download: stderr names the release URL it downloaded from"
  else
    bad "public download: stderr does not name the release URL: $(tail -n 3 "$BS_DIR/c1.err" | tr '\n' '|')"
  fi
  if [ -x "$BS_BIN" ]; then
    ok "public download: the cache holds the unpacked binary"
  else
    bad "public download: no unpacked binary in the cache at $BS_BIN"
  fi
  if [ -z "$(find "$BS_DIR" "$BS_CACHE" -name 'restact-bootstrap.??????' 2>/dev/null)" ] \
     && [ -z "$(find "$BS_CACHE" -name '*.tar.gz' 2>/dev/null)" ]; then
    ok "public download: no temp, staging dir or tarball left behind"
  else
    bad "public download: leftovers: $(find "$BS_DIR" "$BS_CACHE" -name 'restact-bootstrap.??????' 2>/dev/null | tr '\n' ' ')"
  fi

  # Cell 3: cache hit -> a dead base URL is never consulted. The cache is seeded
  # by unpacking the fixture directly, so this pins the cache path on its own.
  rm -rf "$BS_CACHE/restact/restact/$BS_TAG"
  mkdir -p "$BS_CACHE/restact/restact/$BS_TAG"
  tar -xzf "$BS_DIR/fixture/$BS_TAG/$BS_ASSET" -C "$BS_CACHE/restact/restact/$BS_TAG"
  if bs_run "$BS_SHA" "file://$BS_DIR/does-not-exist" "$BS_CACHE" "$BS_DIR/c3.out" "$BS_DIR/c3.err" \
     && [ "$(cat "$BS_DIR/c3.out")" = "$BS_WANT" ] && grep -q 'cache hit' "$BS_DIR/c3.err"; then
    ok "cache hit: a second run starts from the cache with the base URL unreachable"
  else
    bad "cache hit: second run did not start from the cache: $(tail -n 3 "$BS_DIR/c3.err" | tr '\n' '|')"
  fi

  # Cell 2: sha mismatch -> refused, never executed, no tarball kept.
  BS_BAD_CACHE="$BS_DIR/cache-bad"
  BS_WRONG="0000000000000000000000000000000000000000000000000000000000000000"
  if bs_run "$BS_WRONG" "file://$BS_DIR/fixture" "$BS_BAD_CACHE" "$BS_DIR/c2.out" "$BS_DIR/c2.err"; then
    bad "sha mismatch: bootstrap exited 0 (it must refuse)"
  else
    ok "sha mismatch: bootstrap exits nonzero"
  fi
  if [ ! -s "$BS_DIR/c2.out" ]; then
    ok "sha mismatch: the unverified binary never ran (empty stdout)"
  else
    bad "sha mismatch: stdout is not empty, the binary may have run: $(cat "$BS_DIR/c2.out")"
  fi
  if grep -q 'sha256 mismatch' "$BS_DIR/c2.err" && grep -q 'not retried as a source build' "$BS_DIR/c2.err"; then
    ok "sha mismatch: stderr reports the mismatch, and that it is not retried as a source build"
  else
    bad "sha mismatch: stderr does not report it: $(tail -n 3 "$BS_DIR/c2.err" | tr '\n' '|')"
  fi
  if [ -z "$(find "$BS_BAD_CACHE" -name '*.tar.gz' 2>/dev/null)" ] \
     && [ ! -e "$BS_BAD_CACHE/restact/restact/$BS_TAG/restact-$BS_TAG-$BS_TARGET/bin/restact" ]; then
    ok "sha mismatch: no tarball and no unpacked binary left in the cache"
  else
    bad "sha mismatch: files left in the cache: $(find "$BS_BAD_CACHE" -type f 2>/dev/null | tr '\n' ' ')"
  fi
  if [ -z "$(find "$BS_DIR" -name 'restact-bootstrap.??????' 2>/dev/null)" ]; then
    ok "sha mismatch: no temp or staging dir left behind"
  else
    bad "sha mismatch: leftovers: $(find "$BS_DIR" -name 'restact-bootstrap.??????' 2>/dev/null | tr '\n' ' ')"
  fi
  rm -rf "$BS_DIR"
fi

say "negative paths (the command must explain, not just fail)"
cp "$TPL/hello.js" "$DATA_DIR/hello.rb"   # restact deploy takes the language from the extension: .wasm, .js, .py
if out="$(RESTACT_TOKEN="$TOKEN" deploy e2e:nope "$DATA_DIR/hello.rb" --kind action 2>&1)"; then
  bad "deploy with an unsupported language unexpectedly succeeded"
else
  case "$out" in
    *.wasm*.js*.py*) ok "unsupported language -> refused locally, naming the supported extensions" ;;
    *) bad "unsupported-language refusal does not name the extensions: $out" ;;
  esac
  nope="$(curl -gs -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $TOKEN" "$B/act/e2e:nope/code")"
  case "$nope" in
    404|405) ok "nothing was deployed for the refused language ($nope)" ;;
    *) bad "e2e:nope/code answered $nope after a refused deploy (expected 404/405)" ;;
  esac
fi
if out="$(RESTACT_TOKEN="$TOKEN" deploy no-such-obj:hello "$TPL/hello.js" --kind action 2>&1)"; then
  bad "deploy onto a missing object under strict binding unexpectedly succeeded"
else
  case "$out" in
    *409*) ok "strict binding violation -> explained 409" ;;
    *) bad "409 not surfaced: $out" ;;
  esac
fi
if out="$(deploy e2e:anon "$TPL/hello.js" --kind action 2>&1)"; then
  bad "anonymous deploy on an authed host unexpectedly succeeded"
else
  case "$out" in
    *401*) ok "anonymous mutation -> explained 401" ;;
    *) bad "401 not surfaced: $out" ;;
  esac
fi
printf 'function invoke( {' >"$DATA_DIR/broken.js"
if out="$(RESTACT_TOKEN="$TOKEN" deploy e2e:broken "$DATA_DIR/broken.js" --kind action 2>&1)"; then
  bad "syntactically-broken JS unexpectedly deployed"
else
  case "$out" in
    *422*) ok "parse failure -> explained 422 invalid-source" ;;
    *) bad "422 not surfaced: $out" ;;
  esac
fi

say "installer: copy, lock, check, modify, force, uninstall"
TMPPROJ="$(mktemp -d "${TMPDIR:-/tmp}/plugins-e2e.XXXXXX")"
if command -v python3 >/dev/null 2>&1; then
  mkdir -p "$TMPPROJ/.agents/skills"
  printf '%s\n' '{"version":1,"skills":{"ast-grep":{"sourceType":"github"}}}' \
    >"$TMPPROJ/.agents/skills/skills-lock.json"
fi
if "$ROOT/plugins/install-skills.sh" --plugin restact-client --project "$TMPPROJ" >/dev/null; then
  n="$(find "$TMPPROJ/.agents/skills" -mindepth 2 -maxdepth 2 -name SKILL.md | wc -l | tr -d ' ')"
  if [ "$n" = 5 ]; then ok "installed 5 client skills"; else bad "expected 5 skills, found $n"; fi
else
  bad "install-skills.sh failed"
fi
if "$ROOT/plugins/install-skills.sh" --plugin restact-client --project "$TMPPROJ" --check >/dev/null; then
  ok "--check reports up-to-date after install"
else
  bad "--check nonzero right after install"
fi
echo "// local tweak" >>"$TMPPROJ/.agents/skills/restact-http-basics/SKILL.md"
if command -v python3 >/dev/null 2>&1; then
  if "$ROOT/plugins/install-skills.sh" --plugin restact-client --project "$TMPPROJ" >/dev/null 2>&1; then
    bad "reinstall clobbered a locally-modified skill without --force"
  else
    ok "reinstall refuses a locally-modified skill"
  fi
  if "$ROOT/plugins/install-skills.sh" --plugin restact-client --project "$TMPPROJ" --force >/dev/null; then
    ok "--force reinstall succeeds"
  else
    bad "--force reinstall failed"
  fi
  if grep -q 'ast-grep' "$TMPPROJ/.agents/skills/skills-lock.json"; then
    ok "foreign skills-lock.json entry preserved"
  else
    bad "foreign skills-lock.json entry clobbered"
  fi
fi
if "$ROOT/plugins/install-skills.sh" --plugin restact-client --project "$TMPPROJ" --uninstall >/dev/null; then
  if [ -e "$TMPPROJ/.agents/skills/restact-http-basics" ]; then
    bad "uninstall left skill dirs behind"
  else
    ok "uninstall removed the skills"
  fi
else
  bad "uninstall failed"
fi

printf '\n--- %d passed, %d failed ---\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
