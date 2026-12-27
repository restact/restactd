#!/usr/bin/env bash
# Smoke-test a REAL restactd release tarball (and optionally the restact and conformance tarballs), release.md 9.5.
#   smoke.sh <restactd tarball> --flavour slim|full [--commit HEX] [--client <restact tarball>] [<conformance tarball>]
# Exit 0: every check passed. 1: a check failed. 2: usage error (also a busy port).
# Extracts to a scratch prefix and runs bin/restactd from a cwd that is neither the repo nor the prefix,
# bound to 127.0.0.1:$RESTACT_TEST_PORT (default 9351). Checks:
#   --version: the version token equals the tarball's, commit= is 7 lowercase hex (equal to --commit when given; a *-dev
#     version is exempt from the format), features=none|openbao,otel,postgres, runner tokens
#     equal the shipped SHA256SUMS; boot: layout line `installed`, both tiers on with
#     `(pin: this release build)`, /healthz, /readyz, a JavaScript and a Python verb deploy and invoke;
#   a tampered runner: `javascript: off` and a JavaScript deploy gets 415;
#   RESTACT_DATABASE_URL: slim refuses naming restactd-full, full tries to connect (the driver is in);
#   slim on Linux: ldd lists no libpq or ssl; the conformance tarball passes in-process and under
#   RESTACT_ISOLATION=process, where RESTACT_WORKER_CONFINEMENT is the caller's value if set, else `off` on macOS (no Landlock)
#   and the host default (`required`) on Linux (lib/confinement-default.sh).
#   --client: the restact archive too, on one PATH with restactd as README "Download a release" sets it: its --version token,
#   then the published commands against a fresh host: the README's hello function, the `pages/{id}:visit` action twice and
#   `restact get`, `restact discover`, and the agent walkthrough's `restact mcp` bridge over stdio (tools/list, the bound verb's
#   tool called twice, get_object, call_action). The archives' checksums are checked at publish (the verify stage), not here.
# A `*-dev` tarball (built without RESTACT_RELEASE_VERSION) reports the version token `dev`. A nightly reports the crate
# version it was stamped with: X.Y.Z for `X.Y.Z-nightly.D[.N]`, X.Y.Z-rc.N for `X.Y.Z-rc.N.nightly.D[.N]`.
# Portable to macOS: bash 3.2, POSIX tools, sha256 through python3, never pkill: only the pids started here are killed.
set -u
# Every $0 lookup stays above the first cd: build-target.sh runs this by a relative path.
. "$(dirname "$0")/../lib/confinement-default.sh" || { echo "smoke: cannot source lib/confinement-default.sh" >&2; exit 2; }

usage() { echo "usage: smoke.sh <restactd tarball> --flavour slim|full [--commit HEX] [--client <restact tarball>] [<conformance tarball>]" >&2; exit 2; }
tarball=""; conf=""; flavour=""; want_commit=""; client=""
while [ $# -gt 0 ]; do
  case "$1" in
    --flavour) [ $# -ge 2 ] || usage; flavour="$2"; shift 2 ;;
    --commit) [ $# -ge 2 ] || usage; want_commit="$2"; shift 2 ;;
    --client) [ $# -ge 2 ] || usage; client="$2"; shift 2 ;;
    -*) usage ;;
    *) if [ -z "$tarball" ]; then tarball="$1"; elif [ -z "$conf" ]; then conf="$1"; else usage; fi; shift ;;
  esac
done
case "$flavour" in slim|full) ;; *) usage ;; esac
[ -n "$tarball" ] && [ -f "$tarball" ] || { echo "smoke: restactd tarball not found: ${tarball:-(none)}" >&2; exit 2; }
if [ -n "$conf" ] && [ ! -f "$conf" ]; then echo "smoke: conformance tarball not found: $conf" >&2; exit 2; fi
if [ -n "$client" ] && [ ! -f "$client" ]; then echo "smoke: restact tarball not found: $client" >&2; exit 2; fi
command -v curl >/dev/null 2>&1 || { echo "smoke: curl is required" >&2; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "smoke: python3 is required" >&2; exit 2; }

# The suite's own environment must not leak into the host under test.
PORT="${RESTACT_TEST_PORT:-9351}"
# Only the process-isolation boot gets a confinement value (an explicit one wins, else the shared per-OS rule), so every other
# boot stays pristine; macOS has no Landlock and `required` would refuse to start there.
iso_conf="$(confinement_value "$(uname -s)" "${RESTACT_WORKER_CONFINEMENT:-}")"
for v in $(env | sed -n 's/^\(RESTACT_[A-Za-z0-9_]*\)=.*/\1/p'); do unset "$v"; done
BASE="http://127.0.0.1:$PORT"

work="$(mktemp -d "${TMPDIR:-/tmp}/restact-smoke.XXXXXX")" || exit 2
pids=""
cleanup() {
  for p in $pids; do kill "$p" 2>/dev/null; done
  for p in $pids; do wait "$p" 2>/dev/null; done
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

fails=0
is()   { [ "$1" = "$2" ]; }
ok()   { echo "ok   - $1"; }
bad()  { echo "FAIL - $1"; fails=$((fails + 1)); }
chk()  { if [ "$1" = 0 ]; then ok "$2"; else bad "$2"; fi; }
sha256_of() { python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$1"; }

if curl -s -o /dev/null --max-time 2 "$BASE/healthz" 2>/dev/null; then
  echo "smoke: something already answers on $BASE; set RESTACT_TEST_PORT to a free port" >&2; exit 2
fi

ex="$work/ex"; mkdir -p "$ex" "$work/cwd"
tar -xzf "$tarball" -C "$ex" || { echo "smoke: cannot extract $tarball" >&2; exit 2; }
top="$(ls "$ex")"
# The release version comes from the top directory, restactd[-full]-vX.Y.Z-<target> (the tarball's own name may be anything).
version="$(printf '%s\n' "$top" | sed -E 's/^restactd(-full)?-v(.+)-(x86_64|aarch64)-.*$/\2/')"
if [ "$version" = "$top" ] || [ -z "$version" ]; then echo "smoke: top directory $top is not restactd[-full]-vX.Y.Z-<target>" >&2; exit 2; fi
case "$flavour:$top" in slim:restactd-full-*|full:restactd-v*) echo "smoke: --flavour $flavour does not match $top" >&2; exit 2 ;; esac
prefix="$ex/$top"
bin="$prefix/bin/restactd"
[ -x "$bin" ] || { echo "smoke: $top has no executable bin/restactd" >&2; exit 2; }
cprefix=""
if [ -n "$client" ]; then
  mkdir -p "$work/clx"
  tar -xzf "$client" -C "$work/clx" || { echo "smoke: cannot extract $client" >&2; exit 2; }
  ltop="$(ls "$work/clx")"
  if [ "$ltop" != "restact-v$version-${top#restactd*-v"$version"-}" ]; then echo "smoke: $ltop is not the restact archive matching $top" >&2; exit 2; fi
  cprefix="$work/clx/$ltop"
  [ -x "$cprefix/bin/restact" ] || { echo "smoke: $ltop has no executable bin/restact" >&2; exit 2; }
fi
cd "$work/cwd" || exit 2

# ---- --version -----------------------------------------------------------------------------------
vline="$("$bin" --version 2>&1)"
echo "version line: $vline"
vtok="$(printf '%s\n' "$vline" | awk '{print $2}')"
want_tok="$version"
nightly_re='^([0-9]+\.[0-9]+\.[0-9]+)(-|(-rc\.(0|[1-9][0-9]*))\.)nightly\.[0-9]{8}(\.[1-9][0-9]*)?$'
case "$version" in *-dev) want_tok=dev ;; esac
if [[ "$version" =~ $nightly_re ]]; then want_tok="${BASH_REMATCH[1]}${BASH_REMATCH[3]}"; fi
if [ "$vtok" = "$want_tok" ]; then ok "version token is $want_tok"; else bad "version token '$vtok' differs from the tarball's $version (want $want_tok)"; fi
got_commit="$(printf '%s\n' "$vline" | tr ' ' '\n' | sed -n 's/^commit=//p')"
case "$version" in
  *-dev) ok "commit=$got_commit (a -dev build: format not checked)" ;;
  *) if printf '%s\n' "$got_commit" | grep -Eq '^[0-9a-f]{7}$'; then ok "commit=$got_commit is 7 lowercase hex"; else bad "commit='$got_commit' is not 7 lowercase hex"; fi ;;
esac
if [ -n "$want_commit" ]; then
  if [ "$got_commit" = "$want_commit" ]; then ok "commit equals the expected $want_commit"; else bad "commit='$got_commit' differs from the expected $want_commit"; fi
fi
case "$flavour" in slim) want_feat=none ;; full) want_feat=openbao,otel,postgres ;; esac
got_feat="$(printf '%s\n' "$vline" | tr ' ' '\n' | sed -n 's/^features=//p')"
if [ "$got_feat" = "$want_feat" ]; then ok "features=$want_feat"; else bad "features=$got_feat, want $want_feat for the $flavour flavour"; fi
runners="$prefix/share/restactd/runners"
for t in js py; do
  tok="$(printf '%s\n' "$vline" | tr ' ' '\n' | sed -n "s/^$t-runner=//p")"
  file="${t}_runner.wasm"
  if [ ! -f "$runners/$file" ]; then bad "runner $file is not in the tarball"; continue; fi
  if [ -z "$tok" ]; then bad "--version carries no $t-runner= token: the build is not stamped with its runners"; continue; fi
  [ "$tok" = "$(sha256_of "$runners/$file")" ] && ok "$t-runner token equals the shipped $file" || bad "$t-runner token differs from the shipped $file"
done

# ---- host helpers --------------------------------------------------------------------------------
cur=""; curlog=""
# start_host LOGNAME PREFIX [VAR=value...]: boots PREFIX/bin/restactd on $PORT from the neutral cwd. Sets cur (pid), curlog.
start_host() {
  local name="$1" pre="$2"; shift 2
  curlog="$work/$name.log"
  local data="$work/data-$name"; mkdir -p "$data"
  ( cd "$work/cwd" && exec env RESTACT_BIND="127.0.0.1:$PORT" RESTACT_DATA_DIR="$data" "$@" "$pre/bin/restactd" ) >"$curlog" 2>&1 &
  cur=$!
  pids="$pids $cur"
}
# wait_ready: 0 once /healthz answers, 1 if the host exits or 300 s pass.
wait_ready() {
  local i=0
  while [ $i -lt 3000 ]; do
    if curl -sf --max-time 2 "$BASE/healthz" >/dev/null 2>&1; then return 0; fi
    kill -0 "$cur" 2>/dev/null || return 1
    sleep 0.1; i=$((i + 1))
  done
  return 1
}
stop_host() {
  kill "$cur" 2>/dev/null; wait "$cur" 2>/dev/null
  local i=0
  while curl -s -o /dev/null --max-time 1 "$BASE/healthz" 2>/dev/null && [ $i -lt 100 ]; do sleep 0.1; i=$((i + 1)); done
  pids=""
}
code() { curl -s -o /dev/null -w '%{http_code}' --max-time 60 "$@"; }
deploy() { # lang ctype verb source
  curl -s -o /dev/null -w '%{http_code}' --max-time 60 -X POST -H "Content-Type: $2" --data-binary "$4" \
    "$BASE/act/modules?verb=$3&kind=function&lang=$1&wall_ms=30000"
}
dump_log() { echo "---- host log ($1) ----"; tail -40 "$1"; echo "----"; }

# ---- installed-mode boot -------------------------------------------------------------------------
start_host boot "$prefix"
if wait_ready; then
  ok "installed host boots on $BASE"
  grep -q '^layout: installed ' "$curlog"; chk $? "boot line says layout: installed"
  grep -Eq '^javascript: .*\(pin: this release build\)$' "$curlog"; chk $? "javascript: on with (pin: this release build)"
  grep -Eq '^python: .*\(pin: this release build\)$' "$curlog"; chk $? "python: on with (pin: this release build)"
  is "$(code "$BASE/healthz")" 200; chk $? "/healthz is 200"
  is "$(code "$BASE/readyz")" 200; chk $? "/readyz is 200"
  is "$(deploy text/javascript text/javascript smk:js 'function invoke(i){return "js:"+i;}')" 201; chk $? "deploy a JavaScript verb -> 201"
  curl -s --max-time 60 "$BASE/act/smk:js?input=hey" | grep -q 'js:hey'; chk $? "invoke the JavaScript verb"
  is "$(deploy text/x-python text/x-python smk:py 'def invoke(i): return "py:"+i')" 201; chk $? "deploy a Python verb -> 201"
  curl -s --max-time 60 "$BASE/act/smk:py?input=hey" | grep -q 'py:hey'; chk $? "invoke the Python verb"
else
  bad "installed host did not become ready"; dump_log "$curlog"
fi
stop_host

# ---- a tampered runner ---------------------------------------------------------------------------
tam="$work/tampered"; cp -R "$prefix" "$tam" && printf 'x' >>"$tam/share/restactd/runners/js_runner.wasm"
start_host tamper "$tam"
if wait_ready; then
  grep -q '^javascript: off' "$curlog"; chk $? "a tampered js_runner.wasm gives javascript: off"
  grep -Eq '^python: .*\(pin: this release build\)$' "$curlog"; chk $? "the untouched Python tier stays on"
  is "$(deploy text/javascript text/javascript smk:js 'function invoke(i){return i;}')" 415; chk $? "a JavaScript deploy on the tampered host gets 415"
else
  bad "the tampered-runner host did not become ready"; dump_log "$curlog"
fi
stop_host
rm -rf "$tam"

# ---- RESTACT_DATABASE_URL ------------------------------------------------------------------------
DBURL='postgres://smoke:smoke@127.0.0.1:1/smoke?sslmode=disable'
start_host db "$prefix" RESTACT_DATABASE_URL="$DBURL" RESTACT_PG_ALLOW_PLAINTEXT=1
i=0; while kill -0 "$cur" 2>/dev/null && [ $i -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
if kill -0 "$cur" 2>/dev/null; then
  bad "RESTACT_DATABASE_URL: the host kept running (expected a refusal or a connection failure)"
else
  wait "$cur" 2>/dev/null; dbrc=$?
  if [ "$flavour" = slim ]; then
    is "$dbrc" 1; chk $? "slim with RESTACT_DATABASE_URL exits 1 (got $dbrc)"
    grep -q 'restactd-full' "$curlog"; chk $? "the slim refusal names restactd-full"
  else
    [ "$dbrc" != 0 ]; chk $? "full with an unreachable RESTACT_DATABASE_URL fails to boot (exit $dbrc)"
    ! grep -q 'built without the `postgres` feature' "$curlog"; chk $? "full is not refused for lacking the postgres feature"
  fi
fi
kill "$cur" 2>/dev/null; wait "$cur" 2>/dev/null; pids=""

# ---- slim: no libpq or ssl ----------------------------------------------------------------------
if [ "$flavour" = slim ] && [ "$(uname -s)" = Linux ] && command -v ldd >/dev/null 2>&1; then
  libs="$(ldd "$bin" 2>&1)"
  ! printf '%s\n' "$libs" | grep -Eqi 'libpq|libssl|libcrypto'; chk $? "ldd lists no libpq or ssl on the slim binary"
fi

# ---- the restact client archive: the published commands ------------------------------------------
# The two archives on one PATH, as README "Download a release" sets it, from a cwd outside the repo.
if [ -n "$client" ]; then
  cpath="$prefix/bin:$cprefix/bin:$PATH"
  client_run() { ( cd "$work/cwd" && PATH="$cpath" RESTACT_URL="$BASE" RESTACT_MCP_HOST_URL="$BASE" "$@" ); }
  is "$(PATH="$cpath" command -v restact)" "$cprefix/bin/restact"; chk $? "restact resolves to the restact archive on the shared PATH"
  is "$(PATH="$cpath" command -v restactd)" "$bin"; chk $? "restactd resolves to the restactd archive on the shared PATH"
  cvline="$(client_run restact --version 2>&1)"
  is "$(printf '%s\n' "$cvline" | awk '{print $2}')" "$want_tok"; chk $? "restact --version token is $want_tok ($cvline)"
  start_host client "$prefix"
  if wait_ready; then
    # The verbs are the ones the README and docs/guides/agent-walkthrough.md print.
    cat >"$work/cwd/hello.js" <<'JS'
function invoke(input) {
  return `Hello, ${input || "world"}!`;
}
JS
    cat >"$work/cwd/visit.js" <<'JS'
function invoke(input) {
  const n = (obj.get("visits") ?? 0) + 1;
  obj.set("visits", n);
  return { visits: n };
}
JS
    cat >"$work/cwd/bump.js" <<'JS'
function invoke(input) {
  const n = (obj.get("n") ?? 0) + 1;
  obj.set("n", n);
  return { n };
}
JS
    # README "Deploy and call a verb".
    is "$(client_run restact deploy hello.js --verb greeter:hello --kind function 2>&1)" "deployed greeter:hello"; chk $? "restact deploy hello.js prints deployed greeter:hello"
    is "$(client_run restact call greeter:hello --query input=Ada 2>&1)" "Hello, Ada!"; chk $? "restact call greeter:hello prints Hello, Ada!"
    is "$(client_run restact deploy visit.js --verb 'pages/{id}:visit' --kind action 2>/dev/null)" "deployed pages/{id}:visit"; chk $? "restact deploy visit.js prints deployed pages/{id}:visit"
    is "$(client_run restact call pages/home:visit 2>&1)" '{"visits":1}'; chk $? "restact call pages/home:visit the first time is {\"visits\":1}"
    is "$(client_run restact call pages/home:visit 2>&1)" '{"visits":2}'; chk $? "restact call pages/home:visit the second time is {\"visits\":2}"
    is "$(client_run restact get pages/home 2>&1)" '{"visits":2}'; chk $? "restact get pages/home is {\"visits\":2}"
    dout="$(client_run restact discover 2>&1)"
    printf '%s\n' "$dout" | grep -Eq "^url: +$BASE\$" && printf '%s\n' "$dout" | grep -Eq '^languages: .*text/javascript' \
      && printf '%s\n' "$dout" | grep -Eq '^ +greeter:hello +function' && printf '%s\n' "$dout" | grep -Eq '^ +pages/\{id\}:visit +action'
    chk $? "restact discover names the host, the languages and both deployed verbs"
    client_run restact discover --raw 2>&1 | python3 -I -c 'import json,sys; d=json.load(sys.stdin); sys.exit(0 if "text/javascript" in d["service"]["acceptedSourceLanguages"] else 1)'
    chk $? "restact discover --raw is the discovery document"
    # docs/guides/agent-walkthrough.md: the bridge over stdio.
    is "$(client_run restact deploy bump.js --verb 'counters/{id}:bump' --kind action 2>/dev/null)" "deployed counters/{id}:bump"; chk $? "restact deploy bump.js prints deployed counters/{id}:bump"
    # The bridge runs piped requests at once, so the calls that depend on each other go one at a time, under a deadline.
    cat >"$work/bridge.py" <<'PY'
import json, re, signal, subprocess, sys
p = subprocess.Popen([sys.argv[1], "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
def expired(*_):
    p.kill()
    print("deadline\tthe bridge did not answer in 120 s", flush=True)
    sys.exit(3)
signal.signal(signal.SIGALRM, expired)
signal.alarm(120)
n = [0]
changed = [0]
def send(msg):
    p.stdin.write(json.dumps(msg) + "\n"); p.stdin.flush()
def rpc(method, params=None):
    n[0] += 1
    msg = {"jsonrpc": "2.0", "id": n[0], "method": method}
    if params is not None:
        msg["params"] = params
    send(msg)
    while True:
        line = p.stdout.readline()
        if not line:
            return {"error": "bridge closed"}
        r = json.loads(line)
        if r.get("method") == "notifications/tools/list_changed":
            changed[0] += 1
        if r.get("id") == n[0]:
            return r
def call(name, args):
    r = rpc("tools/call", {"name": name, "arguments": args}).get("result", {})
    if r.get("isError"):
        return "isError: " + json.dumps(r.get("content"))
    return json.dumps(r.get("structuredContent"), separators=(",", ":"))
def tools():
    return " ".join(sorted(t["name"] for t in rpc("tools/list").get("result", {}).get("tools", []) if t["name"].startswith("counters")))
def out(label, value):
    print(label + "\t" + value, flush=True)
# Walkthrough step 2: the three lines piped in at once, then stdin closes; the bridge must still answer tools/list.
doc = "\n".join(['{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"check","version":"0"}}}',
                 '{"jsonrpc":"2.0","method":"notifications/initialized"}',
                 '{"jsonrpc":"2.0","id":2,"method":"tools/list"}']) + "\n"
r = subprocess.run([sys.argv[1], "mcp"], input=doc, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, universal_newlines=True, timeout=60)
out("pipe", " ".join(re.findall(r'"name":"counters[^"]*"', r.stdout)))
rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "check", "version": "0"}})
send({"jsonrpc": "2.0", "method": "notifications/initialized"})
out("tools", tools())
out("bump1", call("counters_-id-__bump", {"__path": "counters/a"}))
out("bump2", call("counters_-id-__bump", {"__path": "counters/a"}))
out("get_object", call("get_object", {"path": "counters/a"}))
out("call_action", call("call_action", {"route": "counters/a:bump"}))
out("cli_get", subprocess.run([sys.argv[1], "get", "counters/a"], stdout=subprocess.PIPE, universal_newlines=True, timeout=60).stdout.strip())
# Walkthrough step 5: the agent deploys a verb; the tool list changes and the verb answers at once.
before = changed[0]
deployed = call("deploy_verb", {"object": "counters/{id}", "verb": "reset", "kind": "action", "language": "text/javascript",
                                "source": "function invoke(input) { obj.set(\"n\", 0); return { n: 0 }; }"})
out("deploy_verb", "ok" if not deployed.startswith("isError") else deployed)
out("tools_after", tools())
out("list_changed", "yes" if changed[0] > before else "no")
out("reset", call("call_action", {"route": "counters/a:reset"}))
p.stdin.close()
try:
    p.wait(timeout=10)
except subprocess.TimeoutExpired:
    p.kill()
PY
    bridge="$(client_run python3 -I "$work/bridge.py" "$cprefix/bin/restact" 2>&1)"
    bget() { printf '%s\n' "$bridge" | sed -n "s/^$1	//p"; }
    is "$(bget pipe)" '"name":"counters_-id-__bump"'; chk $? "the walkthrough's piped tools/list prints \"name\":\"counters_-id-__bump\" (got: $(bget pipe))"
    is "$(bget tools)" "counters_-id-__bump"; chk $? "restact mcp tools/list shows counters_-id-__bump (got: $(bget tools))"
    is "$(bget bump1)" '{"n":1}'; chk $? "tools/call counters_-id-__bump on counters/a is {\"n\":1}"
    is "$(bget bump2)" '{"n":2}'; chk $? "the second tools/call is {\"n\":2}"
    is "$(bget get_object)" '{"n":2}'; chk $? "get_object counters/a is {\"n\":2}"
    is "$(bget call_action)" '{"n":3}'; chk $? "call_action counters/a:bump is {\"n\":3}"
    is "$(bget cli_get)" '{"n":3}'; chk $? "restact get counters/a is {\"n\":3} after the bridge calls"
    is "$(bget deploy_verb)" ok; chk $? "deploy_verb counters/{id}:reset succeeds ($(bget deploy_verb))"
    is "$(bget tools_after)" "counters_-id-__bump counters_-id-__reset"; chk $? "tools/list gains counters_-id-__reset (got: $(bget tools_after))"
    is "$(bget list_changed)" yes; chk $? "the bridge sent notifications/tools/list_changed after deploy_verb"
    is "$(bget reset)" '{"n":0}'; chk $? "call_action counters/a:reset is {\"n\":0}"
    is "$(client_run restact get counters/a 2>&1)" '{"n":0}'; chk $? "restact get counters/a sees the reset: {\"n\":0}"
    # README: a verb that never returns is cut off, and the objects listing.
    echo 'function invoke(input) { while (true) {} }' >"$work/cwd/spin.js"
    client_run restact deploy spin.js --verb greeter:spin --kind function >/dev/null 2>&1
    is "$(client_run restact call greeter:spin 2>&1)" "restact: cpu-budget (HTTP 429): CPU budget exhausted"; chk $? "restact call greeter:spin is refused with the cpu-budget text"
    client_run restact ls objects 2>&1 | grep -q '^pages/home'; chk $? "restact ls objects lists pages/home"
    if [ "$fails" != 0 ]; then echo "---- bridge output ----"; printf '%s\n' "$bridge" | head -10; fi
  else
    bad "the client host did not become ready"; dump_log "$curlog"
  fi
  stop_host

  # docs/guides/caller-walkthrough.md: one function, two callers. The first client host stays unauthenticated (the README and the
  # agent walkthrough deploy anonymously, which an authenticated host refuses); this one checks tokens against a secret.
  # It runs on the fs store, as every host here does; the page's in-memory server answers the same.
  secret="$(python3 -I -c 'import secrets; print(secrets.token_urlsafe(32))')"
  start_host client-auth "$prefix" RESTACT_JWT_SECRET="$secret"
  if wait_ready; then
    grep -q '^auth: HS256 bearer tokens' "$curlog"; chk $? "the authenticated client host logs auth: HS256 bearer tokens"
    mint() { RESTACT_JWT_SECRET="$secret" client_run restactd token mint "$@"; }
    ALICE="$(mint --sub alice --role staff)"; BOB="$(mint --sub bob)"
    distinct=1; if [ -n "$ALICE" ] && [ -n "$BOB" ] && [ "$ALICE" != "$BOB" ]; then distinct=0; fi
    chk "$distinct" "restactd token mint gives alice and bob distinct tokens"
    as() { local t="$1"; shift; RESTACT_TOKEN="$t" client_run "$@" 2>&1; }
    cat >"$work/cwd/summary.js" <<'JS'
function invoke(input) {
  const page = obj.query({ prefix: "library/book/" });
  const titles = page.objects.map(r => r.properties.title);
  const pages = page.objects.reduce((sum, r) => sum + Number(r.properties.pages), 0);
  return { books: titles.length, pages, titles };
}
JS
    seed() { printf '%s\n' "$2" | as "$ALICE" restact put "$1" --content-type application/json >/dev/null; }
    seed library '{"name":"City Library","$policy":{"read":["public"],"inherit":["read"]}}'; chk $? "restact put library as alice exits 0"
    seed library/book/1 '{"title":"Dune","pages":"412","author":"frank-herbert","series":"dune"}'; chk $? "restact put library/book/1 as alice exits 0"
    seed library/book/2 '{"title":"Dune Messiah","pages":"256","author":"frank-herbert","series":"dune","$policy":{"read":["role:staff"]}}'; chk $? "restact put library/book/2 (staff-only) as alice exits 0"
    seed library/book/3 '{"title":"Children of Dune","pages":"444","author":"frank-herbert","series":"dune","$policy":{"read":["role:staff"]}}'; chk $? "restact put library/book/3 (staff-only) as alice exits 0"
    seed library/book/9 '{"title":"Foundation","pages":"255","author":"isaac-asimov","series":"foundation"}'; chk $? "restact put library/book/9 as alice exits 0"
    is "$(as "$ALICE" restact deploy summary.js --verb library:summary --kind function --exec public --deny compose --deny event)" "deployed library:summary"; chk $? "restact deploy summary.js as alice prints deployed library:summary"
    is "$(as "$ALICE" restact call library:summary)" '{"books":4,"pages":1367,"titles":["Dune","Dune Messiah","Children of Dune","Foundation"]}'; chk $? "restact call library:summary as alice sees all four books"
    bobs='{"books":2,"pages":667,"titles":["Dune","Foundation"]}'
    is "$(as "$BOB" restact call library:summary)" "$bobs"; chk $? "restact call library:summary as bob sees the two public books"
    is "$(client_run restact call library:summary 2>&1)" "$bobs"; chk $? "restact call library:summary with no token is bob's answer"
    out="$(as "$BOB" restact get library/book/2)"; rcode=$?
    is "$rcode:$out" "1:restact: not-found (HTTP 404): no object data at /act/library/book/2"; chk $? "restact get library/book/2 as bob is not-found, exit 1 (got $rcode: $out)"
    out="$(as "$BOB" restact ls objects --prefix library/book/)"
    is "$out" "$(printf 'library/book/1  4\nlibrary/book/9  4')"; chk $? "restact ls objects --prefix library/book/ as bob lists only books 1 and 9"
    out="$(printf '%s\n' '{"$policy":{"read":["role:staff"]}}' | as "$BOB" restact put library/book/1 --content-type application/json)"; rcode=$?
    is "$rcode:$out" "4:restact: forbidden (HTTP 403): writing '\$policy' on 'library/book/1' requires its owner"; chk $? "restact put of a policy on library/book/1 as bob is refused with requires its owner, exit 4 (got $rcode: $out)"
    printf '%s\n' '{"$policy":null}' | as "$ALICE" restact put library/book/3 --content-type application/json >/dev/null; chk $? "restact put library/book/3 with a null policy as alice exits 0"
    is "$(as "$BOB" restact call library:summary)" '{"books":3,"pages":1111,"titles":["Dune","Children of Dune","Foundation"]}'; chk $? "restact call library:summary as bob includes book 3 once its policy is removed"
    as "$BOB" restact discover --raw | python3 -I -c '
import json, sys
d = json.load(sys.stdin)
v = [x for x in d["verbs"] if x["route"] == "library:summary"][0]["verb"]
c = v["capabilities"]
ok = c["interfaces"] == ["rest-act:plugin/host", "rest-act:plugin/object", "rest-act:plugin/identity"] and c["world"] == "plugin-object" and "runsAs" not in v
sys.exit(0 if ok else 1)'
    chk $? "restact discover --raw as bob shows library:summary with host, object, identity, world plugin-object and no runsAs"
    is "$(as "$ALICE" restact get library:summary/policy)" '{"execute":"public","owner":"alice","read":"owner","write":"owner"}'; chk $? "restact get library:summary/policy as alice shows execute public, owner alice"
    out="$(as "$ALICE" restact get library:summary/meta)"
    case "$out" in *'"interfaces":["rest-act:plugin/host","rest-act:plugin/object","rest-act:plugin/identity"]'*) true ;; *) false ;; esac; chk $? "restact get library:summary/meta as alice shows the same interfaces"
  else
    bad "the authenticated client host did not become ready"; dump_log "$curlog"
  fi
  stop_host
fi

# ---- conformance tarball -------------------------------------------------------------------------
if [ -n "$conf" ]; then
  cex="$work/cex"; mkdir -p "$cex"
  if tar -xzf "$conf" -C "$cex"; then
    ctop="$(ls "$cex")"; cbin="$cex/$ctop/bin/restact-conformance"
    if [ -x "$cbin" ]; then
      run_conf() { # label [VAR=value...]
        local label="$1"; shift
        start_host "conf-$label" "$prefix" RESTACT_OBJECT_BINDING=implicit "$@"
        if wait_ready; then
          ( cd "$work/cwd" && RESTACT_BASE_URL="$BASE" "$cbin" ) >"$work/conf-$label.out" 2>&1
          local rc=$?
          [ "$rc" = 0 ]; chk $? "restact-conformance passes $label (exit $rc)"
          if [ "$rc" != 0 ]; then echo "---- conformance ($label) ----"; grep -E 'FAIL|fatal|error' "$work/conf-$label.out" | head -20; tail -5 "$work/conf-$label.out"; fi
          ! grep -q 'fixture path env' "$work/conf-$label.out"; chk $? "$label: the fixtures next to the binary were found (no RESTACT_FIX_* needed)"
        else
          bad "the $label host did not become ready"; dump_log "$curlog"
        fi
        stop_host
      }
      run_conf in-process
      echo "smoke: process-isolation leg: RESTACT_WORKER_CONFINEMENT=${iso_conf:-(unset: the host default, required)}"
      # shellcheck disable=SC2086 # iso_conf is empty or one VAR=value word
      run_conf process-isolation RESTACT_ISOLATION=process RESTACT_POLICY_INHERITANCE=1 ${iso_conf:+RESTACT_WORKER_CONFINEMENT=$iso_conf}
    else
      bad "$ctop has no executable bin/restact-conformance"
    fi
  else
    bad "cannot extract the conformance tarball $conf"
  fi
fi

if [ "$fails" = 0 ]; then echo "smoke: PASS ($flavour, $version)"; exit 0; fi
echo "smoke: FAIL ($fails check(s))"; exit 1
