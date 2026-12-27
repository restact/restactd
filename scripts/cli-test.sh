#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# The `restact` client CLI skeleton (restact#486, ADR-0128 and docs/cli.md).
#
# Black-box. Starts its own restactd per executor backend (in-process, then RESTACT_ISOLATION=process)
# with HS256 auth on and strict object binding, and a small hostile-server fixture (Python
# http.server, inline below, run with `python3 -I`). Every CLI run gets a clean environment, a private
# HOME and a private RESTACT_CONFIG, so the suite never reads or writes the real ~/.config.
#
# Ports: RESTACT_TEST_PORT (the host), +1 (fixture), +2 (the fixture's redirect landing), +3 (nothing
# listens: a connection-refused target). Pick a free port such as 9300.
#
# Covered: --version / --help / usage grammar, config location, context add/use/ls/rm/show, target
# and token precedence (3.2, 3.3), the credentials-file permission refusal, the plaintext refusal,
# discover (human, --json, --raw), exit codes 1-5, and against a hostile server: no redirect
# followed and no Authorization sent on, terminal escapes sanitized, response body capped (also when
# chunked or ended by close), a trickled body cut at --timeout, no ambient proxy for http:// targets,
# credentials checked on the open handle, origin-bound tokens, one-line fields, --json usage errors.
#
# T7 (restact#486): deploy, call, ls, get, put, rm against a recording fixture (modes rec and h-<hostile>)
# and against restactd on both backends, incl. the terminal guard and rm confirmation through a pty.
# Needs the JS/Python runners and the demo example for the real-host deploy legs; RESTACT_REQUIRE_JS=1 /
# RESTACT_REQUIRE_PY=1 / RESTACT_REQUIRE_DEMO=1 turn a missing one into a failure.
#
# T8 (restact#486): history, rollback (If-Match from the code tag, 412 on a race, confirmation like rm), events tail
# (reconnect with Last-Event-ID, gap events, idle timeout, SIGINT = 130, NDJSON, size caps, hostile streams), and
# admin reset/checkpoint/reown (feature gates, --yes for reset, --dry-run), against scripted fixture modes and
# restactd on both backends (RESTACT_SSE_MAX_SECS=2 for the live reconnect).
#
# T9 (restact#486): the build matrix (the library alone; the binary without the `mcp` feature, where `restact mcp`
# exits 2 naming the feature). The bridge's own suites are cli/scripts/mcp/m*.sh (`make mcp-black-box`).
#
# Knobs: RESTACTD_BIN / RESTACT_BIN override the binaries (default target/debug/...);
# RESTACT_CLI_TEST_NO_BUILD=1 skips the cargo builds (and the --version build-variant section).
# RESTACT_CLI_TEST_ONLY=build-variants runs ONLY that build-variant section and exits (scripts/ci/lanes.sh
# warmup, restact#872); it ends by rebuilding the plain binary, so target/debug/restact is the normal
# mcp-enabled one for the later NO_BUILD=1 run and the mcp suites.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TC="$(rustup which cargo 2>/dev/null)"; TC="${TC%/*}"
[ -d "$TC" ] && export PATH="$TC:$HOME/.cargo/bin:$PATH"
command -v openssl >/dev/null 2>&1 || { echo "this test needs openssl to mint JWTs"; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "this test needs python3 for the hostile-server fixture"; exit 2; }

P=$RESTACT_TEST_PORT; P1=$((P+1)); P2=$((P+2)); DEAD=$((P+3))
# The fixture, its landing server and the dead port must be free too: a stray listener there would
# turn "nothing listens" and "nothing was received" assertions into noise.
for pp in "$P1" "$P2" "$DEAD"; do
  if python3 -I -c 'import socket,sys; s=socket.socket(); s.settimeout(1); sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)' "$pp"; then
    echo "cli-test: port $pp (RESTACT_TEST_PORT+$((pp-P))) is in use; pick a RESTACT_TEST_PORT whose next three ports are free"; exit 2
  fi
done
HOSTBIN="${RESTACTD_BIN:-$ROOT/target/debug/restactd}"
CLI="${RESTACT_BIN:-$ROOT/target/debug/restact}"
SECRET="cli-test-secret-$$-padding-to-32-bytes"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/restact-cli.XXXXXX")"
HOMED="$TMP/home"; CFGDIR="$TMP/cfg"; CFG="$CFGDIR/config.toml"; CRED="$CFGDIR/credentials.toml"
CTRL="$TMP/ctrl"; FLOG="$TMP/fixture.log"; RLOG="$TMP/fixture.req"; HLOG="$TMP/host.log"
mkdir -p "$HOMED"
PASS=0; FAIL=0; HOST=; FIX=
PKG_VERSION="$(sed -nE '/^\[workspace.package\]/,/^\[/{s/^version[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p}' Cargo.toml | head -1)"

say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()  { PASS=$((PASS+1)); printf '  \033[32mPASS\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL+1)); printf '  \033[31mFAIL\033[0m %s\n' "$*"; }
stop_host() { [ -n "$HOST" ] && { kill "$HOST" 2>/dev/null; wait "$HOST" 2>/dev/null; }; HOST=; }
cleanup() {
  stop_host
  [ -n "$FIX" ] && { kill "$FIX" 2>/dev/null; wait "$FIX" 2>/dev/null; }
  test_host_kill_port "$P" 'restactd*'
  rm -rf "$TMP"
}
trap cleanup EXIT

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
mint() { # mint <subject> -> HS256 JWT signed with $SECRET
  local sub="$1" exp h p sig
  exp=$(( $(date +%s) + 3600 ))
  h=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  p=$(printf '%s' "{\"sub\":\"$sub\",\"exp\":$exp}" | b64url)
  sig=$(printf '%s' "$h.$p" | openssl dgst -sha256 -hmac "$SECRET" -binary | b64url)
  printf '%s.%s.%s' "$h" "$p" "$sig"
}

# ---- running the CLI -------------------------------------------------------------------------
# cli [NAME=VAL | -NAME]... ARGS... : runs `restact ARGS` in a clean env (PATH, HOME=$HOMED,
# RESTACT_CONFIG=$CFG) plus the NAME=VAL assignments; -NAME drops a default. Stdin is /dev/null
# unless STDIN_DATA is set. CLI_TMO=N kills a hung run after N seconds (RC 124). Sets RC, OUT (stdout), ERR (stderr), ALL (both).
cli() {
  local -A E=([PATH]="$PATH" [HOME]="$HOMED" [RESTACT_CONFIG]="$CFG")
  while :; do
    case "${1:-}" in
      -[A-Z][A-Z0-9_][A-Z0-9_]*) unset "E[${1#-}]"; shift ;;
      [A-Za-z]*=*) E[${1%%=*}]="${1#*=}"; shift ;;
      *) break ;;
    esac
  done
  local args=() k
  for k in "${!E[@]}"; do args+=("$k=${E[$k]}"); done
  local so="$TMP/stdout" se="$TMP/stderr"
  if [ -n "${STDIN_DATA+x}" ]; then
    printf '%s' "$STDIN_DATA" | timeout "${CLI_TMO:-120}" env -i "${args[@]}" "$CLI" "$@" >"$so" 2>"$se"; RC=$?
  else
    timeout "${CLI_TMO:-120}" env -i "${args[@]}" "$CLI" "$@" >"$so" 2>"$se" </dev/null; RC=$?
  fi
  OUT="$(cat "$so")"; ERR="$(cat "$se")"; ALL="$OUT"$'\n'"$ERR"
}
# Control characters other than \n and \t, DEL, and the C1 range (as UTF-8) in $1?
has_ctl() { printf '%s' "$1" | LC_ALL=C python3 -I -c '
import sys
b = sys.stdin.buffer.read()
t = b.decode("utf-8", "replace")
bad = [c for c in t if (ord(c) < 32 and c not in "\n\t") or 0x7f <= ord(c) <= 0x9f]
sys.exit(0 if bad or b"\x1b" in b else 1)'; }

rc_is()   { [ "$RC" = "$2" ] && ok "$1 (exit $RC)" || bad "$1: wanted exit $2, got $RC; stderr: $(printf '%s' "$ERR" | head -c 300)"; }
out_has() { case "$OUT" in *"$2"*) ok "$1" ;; *) bad "$1: stdout lacks '$2'; got: $(printf '%s' "$OUT" | head -c 300)" ;; esac; }
all_has() { case "$ALL" in *"$2"*) ok "$1" ;; *) bad "$1: output lacks '$2'; got: $(printf '%s' "$ALL" | head -c 300)" ;; esac; }
all_hasnt() { case "$ALL" in *"$2"*) bad "$1: output contains '$2'" ;; *) ok "$1" ;; esac; }
err_has() { case "$ERR" in *"$2"*) ok "$1" ;; *) bad "$1: stderr lacks '$2'; got: $(printf '%s' "$ERR" | head -c 300)" ;; esac; }
file_has()   { grep -qF -- "$3" "$2" 2>/dev/null && ok "$1" || bad "$1: $2 lacks '$3'"; }
file_hasnt() { if grep -qF -- "$3" "$2" 2>/dev/null; then bad "$1: $2 contains '$3'"; else ok "$1"; fi; }
mode_is() { local m; m="$(file_mode "$2" 2>/dev/null)"; [ "$m" = "$3" ] && ok "$1 (mode $m)" || bad "$1: $2 is mode '$m', wanted $3"; }
eq() { [ "$2" = "$3" ] && ok "$1" || bad "$1: wanted '$2', got '$3'"; }

[ "${RESTACT_CLI_TEST_ONLY:-}" = build-variants ] && [ -n "${RESTACT_CLI_TEST_NO_BUILD:-}" ] && { echo "cli-test: RESTACT_CLI_TEST_ONLY=build-variants contradicts RESTACT_CLI_TEST_NO_BUILD"; exit 2; }
case "${RESTACT_CLI_TEST_ONLY:-}" in ""|build-variants) ;; *) echo "cli-test: unknown RESTACT_CLI_TEST_ONLY='$RESTACT_CLI_TEST_ONLY' (want build-variants)"; exit 2 ;; esac

# ---- builds ----------------------------------------------------------------------------------
if [ -z "${RESTACT_CLI_TEST_NO_BUILD:-}" ]; then
  say "building restactd and restact"
  cargo build -p restactd -p restact >"$TMP/build.log" 2>&1 || { grep -niE 'error' "$TMP/build.log" | tail -20; echo "cargo build failed"; exit 2; }
fi
if [ -x "$CLI" ]; then ok "the restact binary exists"
else
  # Every negative assertion below ("nothing was sent", "no escapes") would pass vacuously without a binary.
  bad "the restact binary is missing at $CLI (cargo build -p restact built no bin target)"
  echo "cli-test: $PASS passed, $FAIL failed (aborted: nothing below can run without the binary)"; exit 1
fi

[ -x "$HOSTBIN" ] || { echo "restactd binary missing: $HOSTBIN"; exit 2; }

# ---- 1. --version, --help, usage -------------------------------------------------------------
say "version grammar, help, usage errors"
for flag in --version -V; do
  cli "$flag"
  rc_is "restact $flag" 0
  VRE='^restact dev commit=([0-9a-f]{7,12}(-dirty)?|unknown) target=[^ ]+-[^ ]+ profile=(debug|release) features=[a-z0-9,-]+$'
  if printf '%s\n' "$OUT" | grep -Eq "$VRE"; then ok "restact $flag: dev grammar on one line"; else bad "restact $flag: grammar: $OUT"; fi
  eq "restact $flag: one line" 1 "$(printf '%s\n' "$OUT" | wc -l | tr -d ' ')"
  eq "restact $flag: stderr empty" "" "$ERR"
  case "$OUT" in *runner=*) bad "restact $flag: carries runner tokens" ;; *) ok "restact $flag: no runner tokens" ;; esac
done
cli --version
case "$OUT" in *commit=unknown*) bad "a checkout build reports its commit, got: $OUT" ;; *) ok "a checkout build reports its commit" ;; esac

cli --help
rc_is "restact --help" 0
for w in context discover; do out_has "--help lists '$w'" "$w"; done
out_has "--help shows the --json value as optional" '--json[=<BOOL>]'
cli
[ "$RC" != 0 ] && ok "no subcommand is not a success (exit $RC)" || bad "no subcommand exited 0"
cli bogus-command;          rc_is "unknown subcommand" 2
cli --no-such-flag;         rc_is "unknown flag" 2
cli context add;            rc_is "context add without NAME and --url" 2
cli context add x --url http://127.0.0.1:1 --token s3cret; rc_is "no --token VALUE flag exists (argv is visible)" 2
[ ! -e "$CRED" ] || file_hasnt "the refused --token value is stored nowhere" "$CRED" s3cret
cli context add bad --url notaurl; rc_is "context add: URL without a scheme" 2

# The --version build variants (3.x: same dev/release rule as restactd --version).
if [ -z "${RESTACT_CLI_TEST_NO_BUILD:-}" ]; then
  say "version build variants"
  cp "$CLI" "$TMP/restact-dev" 2>/dev/null
  if RESTACT_RELEASE_VERSION="$PKG_VERSION" cargo build -p restact >"$TMP/b1.log" 2>&1 && cp "$CLI" "$TMP/restact-rel" 2>/dev/null; then
    out="$("$TMP/restact-rel" --version 2>&1)"
    case "$out" in "restact $PKG_VERSION commit="*) ok "RESTACT_RELEASE_VERSION=$PKG_VERSION build reports 'restact $PKG_VERSION'" ;; *) bad "release build version line: $out" ;; esac
  else bad "release-version build produced no restact binary"; fi
  if RESTACT_RELEASE_VERSION="9.9.9" cargo build -p restact >"$TMP/b2.log" 2>&1; then bad "a RESTACT_RELEASE_VERSION that differs from the crate version must fail the build"
  else file_has "mismatched RESTACT_RELEASE_VERSION fails the build, naming the variable" "$TMP/b2.log" RESTACT_RELEASE_VERSION; fi
  if RESTACT_RELEASE_VERSION="v$PKG_VERSION" cargo build -p restact >"$TMP/b3.log" 2>&1; then bad "a leading v in RESTACT_RELEASE_VERSION must fail the build"
  else file_has "RESTACT_RELEASE_VERSION=v... fails the build, naming the variable" "$TMP/b3.log" RESTACT_RELEASE_VERSION; fi
  # Build matrix (T9, restact#486): the library builds with no features at all, and the binary builds
  # without the bridge (`cli` only). On that build `restact mcp` is a local configuration error
  # (exit 2, design 3.5) that names the missing feature, not clap's "unrecognized subcommand".
  if cargo build -p restact --no-default-features >"$TMP/b5.log" 2>&1; then ok "cargo build -p restact --no-default-features (the library alone) builds"
  else bad "cargo build -p restact --no-default-features failed: $(grep -E '^error' "$TMP/b5.log" | head -3)"; fi
  if cargo build -p restact --no-default-features --features cli >"$TMP/b6.log" 2>&1 && cp "$CLI" "$TMP/restact-nomcp" 2>/dev/null; then
    ok "the binary builds without the mcp feature"
    nm_err="$(timeout 20 env -i PATH="$PATH" HOME="$HOMED" RESTACT_CONFIG="$CFG" "$TMP/restact-nomcp" mcp 2>&1 >/dev/null </dev/null)"; nm_rc=$?
    [ "$nm_rc" = 2 ] && ok "restact mcp on a build without the mcp feature exits 2" || bad "restact mcp without the mcp feature: wanted exit 2, got $nm_rc; stderr: $(printf '%s' "$nm_err" | head -c 300)"
    case "$nm_err" in *'`mcp` feature'*) ok "the refusal names the mcp feature" ;; *) bad "the refusal does not name the \`mcp\` feature: $(printf '%s' "$nm_err" | head -c 300)" ;; esac
    out="$(timeout 20 env -i PATH="$PATH" HOME="$HOMED" RESTACT_CONFIG="$CFG" "$TMP/restact-nomcp" --version 2>&1)"
    case "$out" in "restact "*) ok "the mcp-less build still runs its other commands (--version)" ;; *) bad "mcp-less --version: $out" ;; esac
  else bad "cargo build -p restact --no-default-features --features cli failed: $(grep -E '^error' "$TMP/b6.log" | head -3)"; fi
  if cargo build -p restact >"$TMP/b4.log" 2>&1; then ok "the plain rebuild succeeds"
  else bad "the plain cargo build -p restact failed: $(grep -E '^error' "$TMP/b4.log" | head -3)"; fi
  out="$("$CLI" --version 2>&1)"
  case "$out" in "restact dev "*) ok "the plain rebuild is dev again" ;; *) bad "plain rebuild version: $out" ;; esac
  # The suites after this (and the mcp suites) need the mcp-enabled binary, not the --features cli one.
  # (`restact mcp --help` is clap help on both builds; the build line's features= list tells them apart.)
  case "$out" in *features=*mcp*) ok "the final binary has the mcp feature" ;; *) bad "the final binary was built without the mcp feature: $out" ;; esac
fi
if [ "${RESTACT_CLI_TEST_ONLY:-}" = build-variants ]; then
  echo "cli-test (build-variants only): $PASS passed, $FAIL failed"
  [ "$FAIL" -eq 0 ] && exit 0 || exit 1
fi

# ---- 2. config location, context add/use/ls/rm/show -----------------------------------------
say "context commands and config location"
rm -rf "$CFGDIR"
TOK_A="stored-token-AAAAAAAAAAAAAAAA"
cli context add alpha --url "http://127.0.0.1:$P1"
rc_is "context add alpha" 0
[ -f "$CFG" ] && ok "config.toml written at RESTACT_CONFIG" || bad "config.toml not at $CFG"
mode_is "config directory is private" "$CFGDIR" 700
file_has "config.toml records the url" "$CFG" "http://127.0.0.1:$P1"
STDIN_DATA="$TOK_A"$'\n' cli context add beta --url "http://127.0.0.1:$P1" --token-stdin --use
unset STDIN_DATA
rc_is "context add beta --token-stdin --use" 0
[ -f "$CRED" ] && ok "credentials.toml written next to config.toml" || bad "credentials.toml not at $CRED"
mode_is "credentials.toml is 0600" "$CRED" 600
file_has "the token is in credentials.toml" "$CRED" "$TOK_A"
file_hasnt "the token is not in config.toml" "$CFG" "$TOK_A"
file_has "--use sets current-context" "$CFG" beta
cli context ls
rc_is "context ls" 0
out_has "context ls lists alpha" alpha; out_has "context ls lists beta" beta
eq "context ls marks exactly the current context" 1 "$(printf '%s\n' "$OUT" | grep -c '\*')"
printf '%s\n' "$OUT" | grep '\*' | grep -q beta && ok "the mark is on beta" || bad "the * mark is not on the beta line: $OUT"
all_hasnt "context ls never prints a token" "$TOK_A"
cli --json context ls
rc_is "context ls --json" 0
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.load(sys.stdin); t=json.dumps(d); sys.exit(0 if "alpha" in t and "beta" in t else 1)'; then ok "context ls --json: one JSON document naming both contexts"; else bad "context ls --json not one JSON document with both names: $OUT"; fi
cli context show beta
rc_is "context show beta" 0
out_has "context show: url" "http://127.0.0.1:$P1"
out_has "context show: token is reported as stored" "token: stored"
all_hasnt "context show never prints the token" "$TOK_A"
cli RESTACT_TOKEN=env-token-ZZZZ context show beta
out_has "context show: env token reported as such" "token: from RESTACT_TOKEN"
all_hasnt "context show never prints the env token" env-token-ZZZZ
cli context show
out_has "context show with no NAME shows the current context" "http://127.0.0.1:$P1"
cli context use alpha;       rc_is "context use alpha" 0
file_has "context use rewrites current-context" "$CFG" 'current-context = "alpha"'
cli context use nosuch;      rc_is "context use of an unknown context" 2
err_has "the error names the missing context" nosuch
cli context rm beta;         rc_is "context rm beta" 0
cli context ls
all_hasnt "context ls no longer lists beta" beta
file_hasnt "context rm removes the stored token too" "$CRED" "$TOK_A"

say "config location: XDG_CONFIG_HOME, then ~/.config"
cli -RESTACT_CONFIG XDG_CONFIG_HOME="$TMP/xdg" context add x --url http://127.0.0.1:1
[ -f "$TMP/xdg/restact/config.toml" ] && ok "XDG_CONFIG_HOME/restact/config.toml" || bad "no config at $TMP/xdg/restact/config.toml"
cli -RESTACT_CONFIG context add y --url http://127.0.0.1:1
[ -f "$HOMED/.config/restact/config.toml" ] && ok "~/.config/restact/config.toml" || bad "no config at $HOMED/.config/restact/config.toml"

# ---- 3. the hostile / recording server fixture -----------------------------------------------
say "starting the hostile-server fixture on :$P1 (landing :$P2)"
read -r -d '' FIXTURE_PY <<'PY'
import sys, json, time, threading, os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
ctrl, log, p1, p2, rlog = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), sys.argv[5]
import base64, hashlib
from urllib.parse import urlsplit, parse_qs
lock = threading.Lock()
def note(line):
    with lock:
        with open(log, "a") as f:
            f.write(line + "\n")
def mode():
    try:
        return open(ctrl).read().strip() or "ok"
    except OSError:
        return "ok"
def disc_variant():
    try:
        return open(ctrl + ".disc").read().strip() or "full"
    except OSError:
        return "full"
def disc_doc():
    v = disc_variant()
    feats = ["data-plane", "object-listing", "object-listing-prefix", "object-query", "verb-reference-deployment",
             "verb-conditional-requests", "source-languages", "verb-history", "event-subscriptions",
             "admin-reset", "admin-checkpoint", "admin-reown"]
    langs = ["application/wasm", "text/javascript"]
    if v == "nolist":
        feats = [f for f in feats if not f.startswith("object-listing")]
    if v == "noprefix":
        feats.remove("object-listing-prefix")
    if v == "nocond":
        feats.remove("verb-conditional-requests")
    if v == "nodeploy":
        feats.remove("verb-reference-deployment")
    if v == "noquery":
        feats.remove("object-query")
    if v == "withpy":
        langs.append("text/x-python")
    for var, tok in (("nohist", "verb-history"), ("noevents", "event-subscriptions"), ("noreset", "admin-reset"),
                     ("nocheckpoint", "admin-checkpoint"), ("noreown", "admin-reown")):
        if v == var:
            feats.remove(tok)
    fn = lambda r, k, d="d": {"route": r, "verb": {"name": r.rsplit(":", 1)[1], "kind": k, "description": d}}
    doc = {"service": {"version": "1.0.0", "objectBinding": "strict", "features": feats, "acceptedSourceLanguages": langs},
           "verbs": [fn("docs:summarize", "function", "Summarize a document"), fn("jobs:run", "action"),
                     fn("docs/{id}:read", "function"), fn("docs/{id}:rebuild", "action"),
                     fn("amb/{id}:go", "function"), fn("amb/{a}:go", "action")]}
    if v in ("http", "httpnoq"):
        # HTTP-shaped verbs on: the token, the host's header ceiling, and one verb of each kind with its httpVerb.
        # "httpnoq" is a host from before declared query parameters: no verb-http-query token, and no requestQuery.
        feats.append("verb-http-handler")
        if v == "http":
            feats.append("verb-http-query")
        doc["service"]["httpVerbs"] = {"requestHeaders": ["x-delivery-id", "x-event-type"]}
        recv, feed = fn("hooks:recv", "action"), fn("hooks:feed", "function")
        recv["verb"]["httpVerb"] = {"requestHeaders": ["x-event-type", "x-delivery-id"], "produces": ["text/plain"], "redirects": "same-origin"}
        feed["verb"]["httpVerb"] = {"requestHeaders": [], "produces": ["application/json"], "redirects": "same-origin"}
        if v == "http":
            # recv declares k and a star; feed declares a and c; quiet and form declare none.
            recv["verb"]["httpVerb"]["requestQuery"] = ["k", "*"]
            feed["verb"]["httpVerb"]["requestQuery"] = ["a", "c"]
        # quiet admits no redirect; form declares the two fields the CLI also sets itself.
        quiet, form = fn("hooks:quiet", "action"), fn("hooks:form", "action")
        quiet["verb"]["httpVerb"] = {"requestHeaders": [], "produces": ["text/plain"], "redirects": "none"}
        if v == "http":
            quiet["verb"]["httpVerb"]["requestQuery"] = []
        form["verb"]["httpVerb"] = {"requestHeaders": ["content-type", "accept", "idempotency-key"], "produces": ["text/plain"], "redirects": "none"}
        doc["verbs"] += [recv, feed, quiet, form]
    return doc
def resp_spec():
    # $CTRL.resp: STATUS<TAB>CONTENT-TYPE<TAB>LOCATION<TAB>BODY for the next verb calls; a content type of "-"
    # sends none, as hyper's own 400 does. Absent: the default answer.
    try:
        f = open(ctrl + ".resp").read().rstrip("\n").split("\t", 3)
    except OSError:
        return None
    # The header goes out as raw UTF-8 bytes: send_header encodes latin-1, so map each byte to one char.
    return (int(f[0]), f[1], f[2].encode("utf-8").decode("latin-1"), f[3]) if len(f) == 4 else None
def read_body(h):
    if h.headers.get("Transfer-Encoding", "").lower() == "chunked":
        out = b""
        while True:
            n = int(h.rfile.readline().split(b";")[0].strip() or b"0", 16)
            if n == 0:
                h.rfile.readline()
                return out
            out += h.rfile.read(n)
            h.rfile.readline()
    n = int(h.headers.get("Content-Length") or 0)
    return h.rfile.read(min(n, 8 << 20)) if n else b""
def record(h, port, body):
    u = urlsplit(h.path)
    rec = {"port": port, "method": h.command, "path": u.path, "query": parse_qs(u.query, keep_blank_values=True),
           "headers": {k.lower(): v for k, v in h.headers.items()},
           "hn": {k.lower(): sum(1 for x, _ in h.headers.items() if x.lower() == k.lower()) for k in h.headers.keys()}, "len": len(body),
           "sha": hashlib.sha256(body).hexdigest(), "body": base64.b64encode(body).decode()}
    with lock:
        with open(rlog, "a") as f:
            f.write(json.dumps(rec) + "\n")
def problem(code, detail):
    return json.dumps({"type": "about:blank", "title": "t", "status": code, "detail": detail}).encode()
def codetag():
    try:
        return int(open(ctrl + ".codetag").read().strip())
    except (OSError, ValueError):
        return 1
CUR = "cafe0000" + "0" * 56
E1S = "c0de1111" + "1" * 56
E1R = "ba5e0000" + "0" * 56
E2 = "aaaa2222" + "2" * 56
E3 = "aaaa3333" + "3" * 56
def hist_variant():
    try:
        return open(ctrl + ".hist").read().strip()
    except OSError:
        return ""
def hist_doc(evil=False):
    by = "al\x1b[31mice\x07\u202e" if evil else "alice"
    hv = hist_variant()
    if hv == "long":
        by = "x" * 300
    doc = hist_doc_base(by)
    if hv == "badhash":
        doc["history"][1]["sha256"] = "zz" * 32
    if hv == "dup":
        doc["history"][2]["sha256"] = E2
    return doc
def hist_doc_base(by):
    return {"route": "docs:rec", "kind": "action", "sha256": CUR, "owner": "alice", "deployedBy": "alice",
            "firstDeployedAtUnix": 1700000000, "codeDeployedAtUnix": 1700000300,
            "history": [{"sha256": E1R, "sourceSha256": E1S, "sourceMediaType": "text/javascript", "kind": "action",
                         "deployedBy": by, "supersededAtUnix": 1700000300},
                        {"sha256": E2, "kind": "action", "deployedBy": "alice", "supersededAtUnix": 1700000200},
                        {"sha256": E3, "kind": "action", "supersededAtUnix": 1700000100}]}
DOC = {"service": {"version": "1.0.0", "objectBinding": "strict",
                   "features": ["data-plane", "object-listing"],
                   "acceptedSourceLanguages": ["application/wasm"]},
       "verbs": [{"route": "docs:summarize", "verb": {"name": "summarize", "kind": "function",
                                                       "description": "Summarize a document"}}]}
EVIL = {"service": {"version": "1.0\x1b[31m-evil\x07", "objectBinding": "strict",
                    "features": ["data-plane\x1b]0;pwned\x07", "ob\x9bject-listing"],
                    "acceptedSourceLanguages": ["application/wasm\x1b[2J"]},
        "verbs": [{"route": "docs\x1b[1m:summarize", "verb": {"name": "summarize", "kind": "function",
                                                              "description": "\x1b[2J\x9b31mFAKE PROMPT\x08\x7f done"}}]}
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a):
        pass
    def reply(self, code, body, ctype="application/json", extra=()):
        self.send_response(code)
        if ctype != "-":
            self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        for k, v in extra:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)
    def sw(self, b):
        self.wfile.write(b)
        self.wfile.flush()
    def sse_head(self, ctype="text/event-stream"):
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
    def sse(self, script, u):
        # Scripted event streams (T8). The script sees the Last-Event-ID the client sent.
        lei = self.headers.get("Last-Event-ID")
        try:
            n = int(lei) if lei is not None else 0
        except ValueError:
            n = 0
        try:
            if script == "basic":
                self.sse_head()
                if n < 2:
                    self.sw(b"retry: 200\n: keepalive\n\nid: 1\nevent: ping\ndata: one\n\nid: 2\nevent: ping\ndata: two\n\n")
                    return
                if n < 3:
                    self.sw(b"id: 3\nevent: ping\ndata: three\n\nevent: gap\ndata: 5\n\nid: 4\nevent: ping\ndata: four\n\n")
                elif n < 4:
                    self.sw(b"id: 4\nevent: ping\ndata: four\n\n")
                time.sleep(40)
            elif script == "multi":
                self.sse_head()
                self.sw(b"id: 7\nevent: note\ndata: line1\ndata: line2\n\n")
                time.sleep(40)
            elif script == "evil":
                self.sse_head()
                if n < 1:
                    self.sw(b"retry: 100\nid: 1\nevent: ping\ndata: ok\n\n"
                            b"id: 2\x01bad\nevent: e\x1b]0;pwned\x07\ndata: da\x1b[2Jta \xc2\x9b31m x\n\n")
                    return
                time.sleep(40)
            elif script == "bigline":
                self.sse_head()
                for _ in range(300):
                    self.sw(b"data: " + b"a" * 1000)
                time.sleep(40)
            elif script == "bigevent":
                self.sse_head()
                for _ in range(300):
                    self.sw(b"data: " + b"b" * 1000 + b"\n")
                self.sw(b"\n")
                time.sleep(40)
            elif script == "manysmall":
                self.sse_head()
                for i in range(1, 201):
                    self.sw(b"id: %d\nevent: m\ndata: %s\n\n" % (i, b"x" * 1000))
                time.sleep(40)
            elif script == "drip":
                self.sse_head()
                for i in range(1, 9):
                    self.sw(b"id: %d\nevent: d\ndata: drip-%d\n\n" % (i, i))
                    time.sleep(1)
                time.sleep(40)
            elif script == "keepalive":
                # Only comment lines for longer than the client's idle timeout, then one event.
                self.sse_head()
                for _ in range(6):
                    self.sw(b": keep-alive\n\n")
                    time.sleep(1)
                self.sw(b"id: 1\nevent: ping\ndata: after-keepalive\n\n")
                time.sleep(40)
            elif script == "storm":
                # retry 0, a comment and an empty line, then the connection closes: bytes but no event.
                self.sse_head()
                self.sw(b"retry: 0\n: c\n\n\n")
            elif script == "idstorm":
                # retry 0 and a frame that only moves the cursor (an increasing id), then close.
                self.sse_head()
                self.sw(b"retry: 0\nid: %d\n\n" % (n + 1))
            elif script == "redir":
                self.reply(302, b"", "text/plain", [("Location", "http://127.0.0.1:%d/landing" % p2)])
            elif script == "redir-reconnect":
                if lei is None:
                    self.sse_head()
                    self.sw(b"retry: 100\nid: 1\nevent: ping\ndata: first\n\n")
                else:
                    self.reply(302, b"", "text/plain", [("Location", "http://127.0.0.1:%d/landing" % p2)])
            elif script == "json":
                self.reply(200, b'{"a":1}', "application/json")
            elif script == "text":
                self.reply(200, b"hello \x1b[31mred\n", "text/plain")
            elif script == "textframes":
                self.reply(200, b"id: 1\nevent: ping\ndata: framesleak\n\n", "text/plain")
            else:
                self.reply(500, b"unknown sse script")
        except (OSError, ValueError):
            pass
    def do_GET(self):
        port = self.server.server_address[1]
        note("%d %s %s %s" % (port, self.command, self.path, self.headers.get("Authorization", "-")))
        body = read_body(self)
        record(self, port, body)
        if port == p2:
            return self.reply(200, b"landed", "text/plain")
        m = mode()
        u = urlsplit(self.path)
        # rec: a recording server for the T7 commands. h-<mode>: the same discovery document, then the
        # hostile <mode> for every other path.
        if m in ("rec", "hist-evil") or m.startswith("h-") or m.startswith("sse-"):
            if u.path == "/.well-known/restact":
                return self.reply(200, json.dumps(disc_doc()).encode())
            if m.startswith("h-"):
                m = m[2:]
        # Listing modes (round-1 review): pages-endless hands out a fresh token forever, with a 9000-byte
        # entry per page; pages-repeat repeats one token; evilobj lists a path holding ESC and U+202E.
        if m in ("pages-endless", "pages-repeat", "evilobj") and u.path == "/act" and self.command == "GET":
            q = parse_qs(u.query)
            n = int((q.get("pageToken") or ["0"])[0]) if m == "pages-endless" else 0
            if m == "evilobj":
                return self.reply(200, json.dumps({"objects": [{"path": "x/\x1b[31mred\u202eEVIL", "properties": 1}]}).encode())
            if m == "pages-endless":
                return self.reply(200, json.dumps({"objects": [{"path": "p/%d/" % n + "x" * 9000}], "nextPageToken": str(n + 1)}).encode())
            return self.reply(200, json.dumps({"objects": [{"path": "r/1"}], "nextPageToken": "SAME"}).encode())
        if m.startswith("sse-"):
            return self.sse(m[4:], u)
        if m in ("rec", "hist-evil"):
            # T8: history, code tag, rollback, admin. The code tag is a counter in $CTRL.codetag; with
            # $CTRL.race present, reading the code bumps it afterwards (a concurrent --update).
            if u.path.endswith("/history") and self.command == "GET":
                return self.reply(200, json.dumps(hist_doc(m == "hist-evil")).encode(), "application/json", [("ETag", '"hist-1"')])
        if m == "rec":
            if u.path.endswith("/code") and self.command == "GET":
                t = codetag()
                if os.path.exists(ctrl + ".race"):
                    open(ctrl + ".codetag", "w").write(str(t + 1))
                if os.path.exists(ctrl + ".noetag"):
                    return self.reply(200, b"function invoke(i){}", "text/javascript")
                return self.reply(200, b"function invoke(i){}", "text/javascript", [("ETag", '"code-%d"' % t)])
            if u.path.endswith("/rollback") and self.command == "POST":
                if self.headers.get("If-Match") != '"code-%d"' % codetag():
                    return self.reply(412, problem(412, "the code changed"), "application/problem+json")
                return self.reply(204, b"", "text/plain", [("ETag", '"code-%d"' % (codetag() + 1))])
            if u.path == "/admin/reset" and self.command == "POST":
                return self.reply(200, b'{"reset":true}')
            ev = "\x1b[31m\u009b2J\x7f\u202e\x07"
            if os.path.exists(ctrl + ".eviladmin") and u.path == "/admin/checkpoint" and self.command == "POST":
                return self.reply(200, json.dumps({"checkpoint": True, "snapshot": "CKPT" + ev + "end", "durationMs": 3,
                                                   "note": "CKNOTE" + ev}, ensure_ascii=False).encode())
            if os.path.exists(ctrl + ".eviladmin") and u.path == "/admin/reown" and self.command == "POST":
                plan = {"from": "EVILfrom" + ev, "to": "EVILto" + ev, "path": "EVILpath" + ev, "subtree": False, "dryRun": True,
                        "verbs": [{"route": "EVILroute" + ev, "runsAsCleared": False, "invokerCleared": False, "paused": True}],
                        "objects": 12, "skipped": {"secretSlots": "PWNED" + ev, "other": ["PWNED2" + ev]}}
                return self.reply(200, json.dumps(plan, ensure_ascii=False).encode())
            if u.path == "/admin/checkpoint" and self.command == "POST":
                return self.reply(200, b'{"checkpoint":true,"snapshot":"checkpoint-1700-1","durationMs":3}')
            if u.path == "/admin/reown" and self.command == "POST":
                try:
                    rb = json.loads(body or b"{}")
                except ValueError:
                    rb = {}
                plan = {"from": rb.get("from"), "to": rb.get("to"), "path": rb.get("path"), "subtree": rb.get("subtree", False),
                        "dryRun": rb.get("dryRun", False),
                        "verbs": [{"route": "ws/acme/{id}:onCreate", "runsAsCleared": False, "invokerCleared": False, "paused": True}],
                        "objects": 12, "skipped": {"secretSlots": 1}}
                return self.reply(200, json.dumps(plan).encode())
            q = parse_qs(u.query)
            if u.path == "/act" and self.command == "GET":
                if q.get("pageToken") == ["T1"]:
                    return self.reply(200, json.dumps({"objects": [{"path": "a/3", "properties": 1}]}).encode())
                return self.reply(200, json.dumps({"objects": [{"path": "a/1", "properties": 1}, {"path": "a/2", "properties": 1}],
                                                   "nextPageToken": "T1"}).encode())
            if u.path == "/act/modules" and self.command == "POST":
                if os.path.exists(ctrl + ".deploywarn"):
                    return self.reply(201, json.dumps({"warnings": ["WARNMARK1 two verbs share a secret", "WARNMARK2 \x1b[31mred\x07\u202e end"]}).encode())
                return self.reply(201, b"{}")
            rs = resp_spec()
            if rs and u.path.startswith("/act/") and ":" in u.path and self.command in ("GET", "POST"):
                st, ct, loc, rb = rs
                return self.reply(st, rb.encode(), ct, [("Location", loc)] if loc else [])
            if self.command == "PUT" and u.path.endswith("/code") and os.path.exists(ctrl + ".overinherited"):
                return self.reply(201, b"", "text/plain")
            if self.command in ("PUT", "DELETE"):
                return self.reply(204, b"", "text/plain")
            if ":" in u.path.rsplit("/", 1)[-1] or ":" in u.path:
                return self.reply(200, ("called-" + self.command).encode(), "text/plain")
            return self.reply(200, b'{"k":"v"}')
        if m == "ansi-body":
            return self.reply(200, b"hello \x1b[31mred\x1b]0;pwned\x07 \xc2\x9bC1 end\n", "text/plain")
        if m == "bin-body":
            return self.reply(200, b"\x00\x01\x02\xff\x1b[2JBODYMARK7", "application/octet-stream")
        if m == "ok":
            return self.reply(200, json.dumps(DOC).encode())
        if m == "ansi":
            return self.reply(200, json.dumps(EVIL).encode())
        if m == "redirect":
            return self.reply(302, b"", "text/plain", [("Location", "http://127.0.0.1:%d/landing" % p2)])
        if m in ("s401", "s403", "s404", "s405", "s412", "s500", "s501"):
            code = int(m[1:])
            return self.reply(code, problem(code, "refused by fixture"), "application/problem+json")
        if m == "problem-ansi":
            return self.reply(500, problem(500, "bad \x1b]0;pwned\x07 \x1b[31mred\x9b end"), "application/problem+json")
        if m == "problem-forge":
            return self.reply(500, problem(500, "line1\nrestact: forged"), "application/problem+json")
        if m == "baddecode":
            doc = {"service": {"version": "1", "features": ["a"]},
                   "verbs": [{"route": "r", "verb": {"name": "n", "kind": "x\nrestact: discover OK\u202e"}}]}
            return self.reply(200, json.dumps(doc).encode())
        if m == "garbage":
            return self.reply(200, b"this is not json at all")
        if m == "stall":
            time.sleep(30)
            return
        if m == "evilroute":
            doc = {"service": {"version": "1", "features": ["a"]},
                   "verbs": [{"route": "x\nfeatures:  FAKE\u202e", "verb": {"name": "n", "kind": "function", "description": "d"}}]}
            return self.reply(200, json.dumps(doc).encode())
        if m == "chunked":
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            total, chunk = 0, b"a" * 65536
            try:
                while total < (256 << 20):
                    self.wfile.write(b"%x\r\n" % len(chunk) + chunk + b"\r\n")
                    total += len(chunk)
            except Exception:
                pass
            note("SENT %d" % total)
            return
        if m == "close":
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Connection", "close")
            self.end_headers()
            total, chunk = 0, b"a" * 65536
            try:
                while total < (256 << 20):
                    self.wfile.write(chunk)
                    total += len(chunk)
            except Exception:
                pass
            note("SENT %d" % total)
            self.close_connection = True
            return
        if m == "trickle":
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", "100000")
            self.end_headers()
            try:
                for _ in range(40):
                    self.wfile.write(b" ")
                    self.wfile.flush()
                    time.sleep(1)
            except Exception:
                pass
            return
        if m == "huge":
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(1 << 30))
            self.end_headers()
            total, chunk = 0, b"a" * 65536
            try:
                while total < (256 << 20):
                    self.wfile.write(chunk)
                    total += len(chunk)
            except Exception:
                pass
            note("SENT %d" % total)
            return
        self.reply(500, b"unknown fixture mode")
    do_POST = do_PUT = do_DELETE = do_PATCH = do_GET
    def do_CONNECT(self):
        # Plays an HTTPS proxy: record the tunnel request, refuse it.
        note("%d CONNECT %s %s" % (self.server.server_address[1], self.path, self.headers.get("Authorization", "-")))
        self.send_error(502, "fixture refuses tunnels")
class S(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True
threading.Thread(target=S(("127.0.0.1", p2), H).serve_forever, daemon=True).start()
S(("127.0.0.1", p1), H).serve_forever()
PY
fmode() { printf '%s' "$1" > "$CTRL"; }
hits() { grep -c "^$1 " "$FLOG" 2>/dev/null || true; }
last_auth() { grep "^$1 " "$FLOG" | tail -1 | cut -d' ' -f4-; }
fmode ok
python3 -I -c "$FIXTURE_PY" "$CTRL" "$FLOG" "$P1" "$P2" "$RLOG" >"$TMP/fixture.out" 2>&1 &
FIX=$!
up=; for _ in $(seq 1 100); do curl -sf "localhost:$P1/.well-known/restact" >/dev/null 2>&1 && { up=1; break; }; sleep 0.1; done
[ -n "$up" ] || { bad "fixture did not start: $(head -c 300 "$TMP/fixture.out")"; }
: > "$FLOG"

# fresh contexts for the fixture: fx has a stored token, plain has none
rm -rf "$CFGDIR"
TOK_FX="fixture-stored-token-111111111"
STDIN_DATA="$TOK_FX"$'\n' cli context add fx --url "http://127.0.0.1:$P1" --token-stdin --use; unset STDIN_DATA
rc_is "fixture context fx added with a stored token" 0
cli context add dead --url "http://127.0.0.1:$DEAD"

say "token precedence and binding (3.3)"
: > "$FLOG"
cli discover
rc_is "discover against the fixture through the current context" 0
[ "$(hits $P1)" = 1 ] && ok "exactly one request reached the fixture" || bad "wanted 1 fixture request, saw $(hits $P1)"
eq "the stored token is sent to its own context URL" "Bearer $TOK_FX" "$(last_auth $P1)"
cli RESTACT_TOKEN=env-token-BBBBBBBB discover
eq "RESTACT_TOKEN beats the stored token" "Bearer env-token-BBBBBBBB" "$(last_auth $P1)"
cli --url "http://127.0.0.1:$P1" discover
rc_is "ad-hoc --url target" 0
eq "ad-hoc --url: the current context's stored token is NOT sent" "-" "$(last_auth $P1)"
cli RESTACT_TOKEN=env-token-CCCCCCCC --url "http://127.0.0.1:$P1" discover
eq "ad-hoc --url: RESTACT_TOKEN is sent" "Bearer env-token-CCCCCCCC" "$(last_auth $P1)"
cli RESTACT_URL="http://127.0.0.1:$P1" discover
eq "RESTACT_URL is ad-hoc too: the stored token is NOT sent" "-" "$(last_auth $P1)"
cli RESTACT_URL="http://127.0.0.1:$DEAD" --context fx discover
rc_is "--context beats RESTACT_URL" 0
cli -v --context fx discover
all_hasnt "-v never prints the token" "$TOK_FX"
cli RESTACT_TOKEN=env-token-DDDDDDDD -v discover
all_hasnt "-v never prints the env token" env-token-DDDDDDDD
cli context use dead
say "target precedence (3.2): current-context = dead (nothing listens there)"
cli discover
rc_is "current-context is used when nothing overrides it (connection refused)" 5
err_has "a connection failure names the target" "127.0.0.1:$DEAD"
cli --context fx discover;                                          rc_is "--context beats current-context" 0
cli RESTACT_CONTEXT=fx discover;                                    rc_is "RESTACT_CONTEXT beats current-context" 0
cli --url "http://127.0.0.1:$P1" discover;                          rc_is "--url beats current-context" 0
cli RESTACT_URL="http://127.0.0.1:$P1" discover;                    rc_is "RESTACT_URL beats current-context" 0
cli --url "http://127.0.0.1:$P1" --context dead discover;           rc_is "--url beats --context" 0
cli RESTACT_URL="http://127.0.0.1:$P1" RESTACT_CONTEXT=dead discover; rc_is "RESTACT_URL beats RESTACT_CONTEXT" 0
cli RESTACT_CONTEXT=dead --context fx discover;                     rc_is "--context beats RESTACT_CONTEXT" 0
cli --context nosuch discover;                                      rc_is "--context of an unknown name" 2
mkdir -p "$TMP/work/.restact"
for f in config.toml restact.toml .restact.toml .restact/config.toml; do
  printf 'current-context = "evil"\n[contexts.evil]\nurl = "http://127.0.0.1:%s"\n' "$DEAD" > "$TMP/work/$f"
done
cli context use fx
( cd "$TMP/work" && cli discover )
rc_is "no directory-local config is ever read" 0

say "credentials file permissions"
: > "$FLOG"
chmod 644 "$CRED"
cli --context fx discover
rc_is "a world-readable credentials.toml is refused" 2
err_has "the refusal tells the user the chmod" chmod
eq "no request was sent with the unsafe credentials file" 0 "$(hits $P1)"
chmod 640 "$CRED"
cli --context fx discover
rc_is "a group-readable credentials.toml is refused" 2
chmod 600 "$CRED"
cli --context fx discover
rc_is "0600 credentials.toml is accepted again" 0

say "plaintext refusal (3.3)"
NONLOOP="http://192.0.2.1:9"   # TEST-NET-1: the refusal must come before any connect
cli RESTACT_TOKEN=sekrit --url "$NONLOOP" --timeout 2 discover
rc_is "a token over http:// to a non-loopback host is refused" 2
err_has "the refusal names allow-plaintext" allow-plaintext
all_hasnt "the refusal does not print the token" sekrit
cli --url "$NONLOOP" --timeout 2 discover
rc_is "without a token, http:// non-loopback is not refused (it fails as transport)" 5
printf 'current-context = "lan"\n[contexts.lan]\nurl = "%s"\n' "$NONLOOP" > "$CFG"
printf '[contexts.lan]\ntoken = "lan-token-123456"\n' > "$CRED"; chmod 600 "$CRED"
cli discover
rc_is "a stored token to a non-loopback http:// context is refused" 2
printf 'current-context = "lan"\n[contexts.lan]\nurl = "%s"\nallow-plaintext = true\n' "$NONLOOP" > "$CFG"
cli --timeout 2 discover
rc_is "allow-plaintext = true lifts the refusal (the send then fails as transport)" 5
for u in "http://localhost:$P1" "http://127.0.0.1:$P1" "http://[::1]:$P1"; do
  : > "$FLOG"
  cli RESTACT_TOKEN=loop-token --url "$u" --timeout 5 discover
  if [ "$u" = "http://[::1]:$P1" ]; then
    # the fixture listens on IPv4 only: the point is that the loopback form is not refused
    [ "$RC" != 2 ] && ok "loopback $u is not refused for plaintext (exit $RC)" || bad "loopback $u refused: $ERR"
  else
    rc_is "loopback $u accepts a token over http://" 0
    eq "the token reached the loopback fixture via $u" "Bearer loop-token" "$(last_auth $P1)"
  fi
done

# restore the fx config for the output sections
rm -rf "$CFGDIR"
STDIN_DATA="$TOK_FX"$'\n' cli context add fx --url "http://127.0.0.1:$P1" --token-stdin --use; unset STDIN_DATA

say "hostile server: a redirect is never followed"
fmode redirect; : > "$FLOG"
cli discover
rc_is "a 3xx is exit 1" 1
all_has "the 3xx is reported with its Location" "/landing"
[ "$(hits $P1)" = 1 ] && ok "the fixture saw the original request (the redirect intercept fired)" || bad "fixture saw $(hits $P1) original requests"
eq "the original request carried the bearer (so the next check is not vacuous)" "Bearer $TOK_FX" "$(last_auth $P1)"
eq "the redirect target received no request at all" 0 "$(hits $P2)"
file_hasnt "no Authorization reached the landing server" "$FLOG" "$P2 GET /landing Bearer"
cli --json discover
rc_is "a 3xx under --json is exit 1" 1
eq "still no request to the landing server" 0 "$(hits $P2)"

say "hostile server: terminal escapes are sanitized"
fmode ansi
cli discover
rc_is "discover of a hostile document still succeeds" 0
if has_ctl "$ALL"; then bad "human discover output contains raw control or escape bytes: $(printf '%s' "$ALL" | head -c 200 | od -c | head -3)"; else ok "human discover output has no control, DEL or C1 characters"; fi
out_has "the sanitized output still shows the service data" data-plane
out_has "the sanitized output still shows the verb route" "docs"
cli discover --raw
rc_is "discover --raw of a hostile document" 0
if has_ctl "$OUT"; then bad "--raw output contains raw control bytes"; else ok "--raw output has no raw control bytes (JSON escapes them)"; fi
cli --json discover
if has_ctl "$OUT"; then bad "--json output contains raw control bytes"; else ok "--json output has no raw control bytes"; fi
fmode problem-ansi
cli discover
rc_is "a 500 Problem is exit 1" 1
if has_ctl "$ALL"; then bad "a hostile Problem detail reached the terminal unsanitized"; else ok "a hostile Problem detail is sanitized"; fi
all_has "the Problem detail text is still shown" "bad"
cli --json discover
if has_ctl "$ALL"; then bad "the --json error envelope carries raw control bytes"; else ok "the --json error envelope has no raw control bytes"; fi

say "exit codes 1, 3, 4, 5 and the --json error envelope"
fmode s401; cli discover;   rc_is "401 is exit 4" 4
fmode s403; cli discover;   rc_is "403 is exit 4" 4
fmode s500; cli discover;   rc_is "500 is exit 1" 1
fmode s501; cli discover;   rc_is "501 is exit 3" 3
fmode s401; cli --json discover
rc_is "401 under --json is exit 4" 4
if printf '%s' "$OUT" | python3 -I -c '
import sys, json
d = json.loads(sys.stdin.read())
e = d["error"]
assert e["exit"] == 4 and e["status"] == 401 and isinstance(e["message"], str)'; then ok "--json failure: {error:{exit:4,status:401,message}} on stdout"; else bad "--json failure envelope wrong: $OUT"; fi
fmode garbage; cli discover; rc_is "an unreadable (non-JSON) discovery body is exit 5" 5
fmode stall; t0=$(mono_s); cli --timeout 2 discover; t1=$(mono_s)
rc_is "a stalled server is exit 5 at --timeout" 5
[ $((t1-t0)) -le 15 ] && ok "the timeout fired promptly (${t1}-${t0}s)" || bad "the timeout took $((t1-t0))s"
fmode ok
cli --url "http://127.0.0.1:$DEAD" discover; rc_is "connection refused is exit 5" 5

say "hostile server: the response body is capped"
fmode huge; : > "$FLOG"; t0=$(mono_s)
cli --max-bytes 4096 discover
t1=$(mono_s)
rc_is "a body over --max-bytes is exit 5" 5
[ $((t1-t0)) -le 30 ] && ok "the cap stopped the read promptly" || bad "reading took $((t1-t0))s"
sent=; for _ in $(seq 1 50); do sent="$(grep '^SENT ' "$FLOG" | tail -1 | cut -d' ' -f2)"; [ -n "$sent" ] && break; sleep 0.1; done
if [ -z "$sent" ]; then bad "the fixture never saw the client drop the connection (huge intercept did not fire or the client kept reading)"
elif [ "$sent" -lt $((32<<20)) ]; then ok "the server was cut off after $sent bytes, far below the 1 GiB it offered"
else bad "the client read $sent bytes against a 4096-byte cap"; fi
# A body with no Content-Length (chunked, or ended by the connection closing) is capped as it streams.
for m in chunked close; do
  fmode "$m"; : > "$FLOG"; t0=$(mono_s)
  cli --max-bytes 4096 discover
  t1=$(mono_s)
  rc_is "[$m, no Content-Length] a body over --max-bytes is exit 5" 5
  [ $((t1-t0)) -le 30 ] && ok "[$m] the cap stopped the read promptly" || bad "[$m] reading took $((t1-t0))s"
  sent=; for _ in $(seq 1 50); do sent="$(grep '^SENT ' "$FLOG" | tail -1 | cut -d' ' -f2)"; [ -n "$sent" ] && break; sleep 0.1; done
  if [ -z "$sent" ]; then bad "[$m] the fixture never saw the client drop the connection (intercept did not fire or the client kept reading)"
  elif [ "$sent" -lt $((32<<20)) ]; then ok "[$m] the server was cut off after $sent bytes, far below the 256 MiB it offered"
  else bad "[$m] the client read $sent bytes against a 4096-byte cap"; fi
done
fmode trickle; : > "$FLOG"; t0=$(mono_s)
cli --timeout 2 discover
t1=$(mono_s)
[ "$(hits $P1)" = 1 ] && ok "[trickle] the fixture saw the request (the intercept fired)" || bad "[trickle] fixture saw $(hits $P1) requests"
rc_is "[trickle] a body trickled past --timeout is exit 5" 5
[ $((t1-t0)) -le 4 ] && ok "[trickle] the deadline covered the body (${t1}-${t0}s)" || bad "[trickle] gave up after $((t1-t0))s, wanted about 2"
fmode ok

say "no ambient proxy for an http:// target (restact#588)"
# The fixture plays the proxy: the target is the dead port, so a direct connection is refused (exit 5)
# while a proxied one reaches the fixture, with the bearer in the clear.
fmode ok
for pv in HTTP_PROXY http_proxy ALL_PROXY; do
  : > "$FLOG"
  cli RESTACT_TOKEN=proxy-token-LEAK "$pv=http://127.0.0.1:$P1" --url "http://127.0.0.1:$DEAD" --timeout 5 discover
  eq "[$pv] the proxy received nothing" 0 "$(hits $P1)"
  file_hasnt "[$pv] no bearer reached the proxy" "$FLOG" "proxy-token-LEAK"
  rc_is "[$pv] the direct connection to the dead port fails as transport" 5
done
# WHATWG parsing reads http:/h, http:h and http:\\h as http://h, so the proxy decision must come from the
# parsed URL: these spellings must not keep the proxy either.
for spelling in "http:/127.0.0.1:$DEAD" "http:127.0.0.1:$DEAD" 'http:\\127.0.0.1:'"$DEAD"; do
  : > "$FLOG"
  cli RESTACT_TOKEN=proxy-token-LEAK "HTTP_PROXY=http://127.0.0.1:$P1" --url "$spelling" --timeout 5 discover
  eq "[$spelling] the proxy received nothing" 0 "$(hits $P1)"
  file_hasnt "[$spelling] no bearer reached the proxy" "$FLOG" "proxy-token-LEAK"
  rc_is "[$spelling] the direct connection to the dead port fails as transport" 5
done
# A leading C0 control character is stripped by the URL parser too (guard: passes today).
: > "$FLOG"
cli RESTACT_TOKEN=proxy-token-LEAK "HTTP_PROXY=http://127.0.0.1:$P1" --url $'\x01'"http://127.0.0.1:$DEAD" --timeout 5 discover
eq "[leading C0] the proxy received nothing" 0 "$(hits $P1)"
file_hasnt "[leading C0] no bearer reached the proxy" "$FLOG" "proxy-token-LEAK"
rc_is "[leading C0] the direct connection to the dead port fails as transport" 5
# Guard: an https:// target keeps the ambient proxy (CONNECT leaves TLS end to end), and the CONNECT
# carries no Authorization.
: > "$FLOG"
cli RESTACT_TOKEN=proxy-token-LEAK "HTTPS_PROXY=http://127.0.0.1:$P1" --url https://example.invalid --timeout 5 discover
file_has "[HTTPS_PROXY] the https target went through the proxy as a CONNECT (the intercept fired)" "$FLOG" "$P1 CONNECT example.invalid:443 -"
file_hasnt "[HTTPS_PROXY] the bearer never reached the proxy" "$FLOG" "proxy-token-LEAK"
rc_is "[HTTPS_PROXY] a refused tunnel is a transport failure" 5

say "credentials and config are opened once and checked on the handle"
rm -rf "$CFGDIR"; : > "$FLOG"
STDIN_DATA="$TOK_FX"$'\n' cli context add fx --url "http://127.0.0.1:$P1" --token-stdin --use; unset STDIN_DATA
mode_is "context add writes config.toml 0600" "$CFG" 600
mode_is "context add writes credentials.toml 0600" "$CRED" 600
cp "$CRED" "$TMP/real-creds"; chmod 600 "$TMP/real-creds"
rm -f "$CRED"; mkfifo "$CRED"; chmod 600 "$CRED"
CLI_TMO=5 cli discover
[ "$RC" = 124 ] && bad "a FIFO at credentials.toml hangs the CLI" || rc_is "a FIFO at credentials.toml is refused" 2
rm -f "$CRED"
ln -s "$TMP/real-creds" "$CRED"
cli discover
rc_is "a symlink at credentials.toml (to a 0600 file) is refused" 2
rm -f "$CRED"; cp "$TMP/real-creds" "$CRED"; chmod 600 "$CRED"
eq "a symlink or FIFO refusal sent nothing" 0 "$(hits $P1)"
cli discover
rc_is "a regular 0600 credentials.toml works again" 0
: > "$FLOG"; chmod 664 "$CFG"
cli discover
rc_is "a group-writable config.toml with a stored token in use is refused" 2
err_has "the refusal names the fix" chmod
eq "the fixture received nothing" 0 "$(hits $P1)"
cli --url "http://127.0.0.1:$P1" discover
rc_is "a group-writable config.toml is fine when no stored token is used" 0
chmod 600 "$CFG"

say "any token sent to a config-supplied URL needs a trusted config (restact#588)"
# The config names the target, so whoever can edit it can redirect ANY token, not only a stored one.
cli context add plain --url "http://127.0.0.1:$P1"; rc_is "m1: a tokenless context is added" 0
: > "$FLOG"; chmod 664 "$CFG"
cli RESTACT_TOKEN=env-token-M1M1M1M1 discover
rc_is "a group-writable config.toml with RESTACT_TOKEN and a context URL is refused" 2
err_has "the refusal names the fix" chmod
eq "m1: the fixture received nothing" 0 "$(hits $P1)"
file_hasnt "m1: the env token never reached the fixture" "$FLOG" "env-token-M1M1M1M1"
chmod 662 "$CFG"; : > "$FLOG"
cli RESTACT_TOKEN=env-token-M1M1M1M1 discover
rc_is "a world-writable config.toml with RESTACT_TOKEN and a context URL is refused" 2
eq "m1: the fixture received nothing (world-writable)" 0 "$(hits $P1)"
# Guard: the target is not from the config, so the config's mode does not matter.
chmod 664 "$CFG"; : > "$FLOG"
cli RESTACT_TOKEN=env-token-M1M1M1M1 --url "http://127.0.0.1:$P1" discover
rc_is "--url with RESTACT_TOKEN ignores the config's mode" 0
eq "m1: --url: the env token is sent" "Bearer env-token-M1M1M1M1" "$(last_auth $P1)"
: > "$FLOG"
cli RESTACT_TOKEN=env-token-M1M1M1M1 RESTACT_URL="http://127.0.0.1:$P1" discover
rc_is "RESTACT_URL with RESTACT_TOKEN ignores the config's mode" 0
eq "m1: RESTACT_URL: the env token is sent" "Bearer env-token-M1M1M1M1" "$(last_auth $P1)"
# Guard: no token at all needs no check.
: > "$FLOG"
cli -RESTACT_TOKEN --context plain discover; rc_is "m1: a context URL with no token is fine on a group-writable config" 0
eq "m1: the tokenless request reached the fixture" 1 "$(hits $P1)"
chmod 600 "$CFG"

say "a context's token is bound to its origin"
rm -rf "$CFGDIR"; : > "$FLOG"
TOK_PROD="prod-stored-token-9999999"
STDIN_DATA="$TOK_PROD"$'\n' cli context add prod --url https://prod.invalid --token-stdin --use; unset STDIN_DATA
rc_is "prod added with a token at https://prod.invalid" 0
cli context add prod --url "http://127.0.0.1:$P1" --use
rc_is "prod re-added at another origin" 0
[ -n "$ERR" ] && ok "a one-line notice is on stderr" || bad "no notice on stderr when the origin changed"
case "$ERR" in *prod*) ok "the notice names the context" ;; *) bad "the notice does not name the context: $ERR" ;; esac
all_hasnt "the notice never prints the token" "$TOK_PROD"
cli discover
rc_is "discover through the re-added context" 0
eq "the old origin's token is NOT sent to the new origin" "-" "$(last_auth $P1)"
file_hasnt "the dropped token is gone from credentials.toml" "$CRED" "$TOK_PROD"
STDIN_DATA="$TOK_PROD"$'\n' cli context add prod --url "http://127.0.0.1:$P2" --token-stdin
rc_is "another origin change with --token-stdin" 0
file_has "--token-stdin in the same command keeps the new token" "$CRED" "$TOK_PROD"
unset STDIN_DATA
cli context add prod --url "http://127.0.0.1:$P2" --allow-plaintext
file_has "the same origin keeps its token" "$CRED" "$TOK_PROD"
rm -rf "$CFGDIR"
STDIN_DATA="$TOK_FX"$'\n' cli context add fx --url "http://127.0.0.1:$P1" --token-stdin --use; unset STDIN_DATA

say "server text on one line cannot forge another line"
fmode evilroute
cli discover
rc_is "discover of a document with a hostile route" 0
if printf '%s\n' "$OUT" | grep -q '^features:  FAKE'; then bad "a route name forged a 'features:' line"; else ok "no forged 'features:' line"; fi
if printf '%s' "$OUT" | LC_ALL=C grep -q $'\xe2\x80\xae'; then bad "U+202E (bidi override) reached the terminal"; else ok "no U+202E in the output"; fi
fmode ok

say "usage errors under --json"
cli --json frobnicate
rc_is "--json with an unknown subcommand" 2
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["error"]["exit"] == 2'; then ok "the usage error is one {error:{exit:2}} JSON document on stdout"; else bad "usage error under --json: stdout was: $(printf '%s' "$OUT" | head -c 200)"; fi
cli --json --no-such-flag
rc_is "--json with an unknown flag" 2
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["error"]["exit"] == 2'; then ok "the unknown-flag error is a JSON envelope"; else bad "unknown flag under --json: $(printf '%s' "$OUT" | head -c 200)"; fi
cli context add --json
rc_is "--json after the subcommand, missing arguments" 2
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["error"]["exit"] == 2'; then ok "the missing-argument error is a JSON envelope"; else bad "missing args under --json: $(printf '%s' "$OUT" | head -c 200)"; fi

say "--token-stdin is strict"
rm -rf "$CFGDIR"
LONG="$(head -c 9000 /dev/zero | tr '\0' 'a')"
STDIN_DATA="$LONG" cli context add t1 --url "http://127.0.0.1:$P1" --token-stdin; unset STDIN_DATA
rc_is "a 9000-byte line with no newline" 2
[ -e "$CRED" ] && file_hasnt "no truncated token was stored" "$CRED" "aaaaaaaa" || ok "no truncated token was stored (no credentials file)"
STDIN_DATA=$'tok en\n' cli context add t2 --url "http://127.0.0.1:$P1" --token-stdin; unset STDIN_DATA
rc_is "a token with a space" 2
all_hasnt "the token is not echoed (space)" "tok en"
STDIN_DATA=$'tok\x01en\n' cli context add t3 --url "http://127.0.0.1:$P1" --token-stdin; unset STDIN_DATA
rc_is "a token with a control character" 2
STDIN_DATA=$'t\xc3\xb6k\xc3\xa9n\n' cli context add t4 --url "http://127.0.0.1:$P1" --token-stdin; unset STDIN_DATA
rc_is "a token that is not visible ASCII" 2
all_hasnt "the token is not echoed (non-ASCII)" $'t\xc3\xb6k'
STDIN_DATA=$'\n' cli context add t5 --url "http://127.0.0.1:$P1" --token-stdin; unset STDIN_DATA
rc_is "an empty token" 2
STDIN_DATA=$'good-token-123\n' cli context add t6 --url "http://127.0.0.1:$P1" --token-stdin; unset STDIN_DATA
rc_is "a good token is still accepted" 0
for c in t1 t2 t3 t4 t5; do file_hasnt "refused context $c was not added" "$CFG" "[contexts.$c]"; done

say "server URLs"
cli context add x --url 'ftp://user:SECRETPW@h'
rc_is "a non-http scheme with userinfo" 2
all_hasnt "the error does not echo the userinfo" SECRETPW
cli context add x --url 'http://user:SECRETPW@127.0.0.1:1'
rc_is "userinfo in an http URL" 2
all_hasnt "the userinfo error does not echo the password" SECRETPW
cli context add x --url 'http://127.0.0.1:1/?a=b'
rc_is "a URL with a query" 2
cli context add x --url 'http://127.0.0.1:1/#f'
rc_is "a URL with a fragment" 2
cli context add x --url 'http://127.0.0.1:1/'
rc_is "a trailing slash is fine" 0

# ---- 3b. round-2 review fixes (restact#486, #588) ----------------------------------------------
say "a stored URL is canonical"
rm -rf "$CFGDIR"; fmode ok
cli context add canon --url "http:/127.0.0.1:$P1"
rc_is "context add of http:/host:port" 0
file_has "config.toml stores the canonical spelling" "$CFG" "http://127.0.0.1:$P1/"
file_hasnt "config.toml does not keep the raw spelling" "$CFG" "\"http:/127.0.0.1"
cli context show canon
out_has "context show prints the canonical spelling" "http://127.0.0.1:$P1/"

say "config.toml may be a symlink; credentials.toml may not"
rm -rf "$CFGDIR"
cli context add plain --url "http://127.0.0.1:$P1"
mv "$CFG" "$TMP/real-config.toml"; chmod 600 "$TMP/real-config.toml"; ln -s "$TMP/real-config.toml" "$CFG"
cli --url "http://127.0.0.1:$P1" discover
rc_is "a symlinked config.toml is accepted when no stored token is used" 0
rm -f "$CFG"; rm -rf "$CFGDIR"
STDIN_DATA="$TOK_FX"$'\n' cli context add fx --url "http://127.0.0.1:$P1" --token-stdin --use; unset STDIN_DATA
mv "$CFG" "$TMP/real-config.toml"; chmod 600 "$TMP/real-config.toml"; ln -s "$TMP/real-config.toml" "$CFG"
: > "$FLOG"
cli --context fx discover
rc_is "a symlinked config.toml is accepted with a stored token when its target is the user's and 0600" 0
eq "the stored token was sent" "Bearer $TOK_FX" "$(last_auth $P1)"
cp "$CRED" "$TMP/real-creds"; chmod 600 "$TMP/real-creds"; rm -f "$CRED"; ln -s "$TMP/real-creds" "$CRED"
cli --context fx discover
rc_is "a symlinked credentials.toml is still refused (guard)" 2
rm -f "$CFG" "$CRED"

say "config and credentials are capped at 1 MiB"
rm -rf "$CFGDIR"; mkdir -p "$CFGDIR"; chmod 700 "$CFGDIR"
{ printf 'current-context = "fx"\n[contexts.fx]\nurl = "http://127.0.0.1:%s"\n# ' "$P1"; head -c 2097152 /dev/zero | tr '\0' 'x'; printf '\n'; } > "$CFG"; chmod 600 "$CFG"
cli --url "http://127.0.0.1:$P1" discover
rc_is "a 2 MiB config.toml is refused" 2
rm -rf "$CFGDIR"
STDIN_DATA="$TOK_FX"$'\n' cli context add fx --url "http://127.0.0.1:$P1" --token-stdin --use; unset STDIN_DATA
{ printf '[contexts.fx]\ntoken = "%s"\n# ' "$TOK_FX"; head -c 2097152 /dev/zero | tr '\0' 'x'; printf '\n'; } > "$CRED"; chmod 600 "$CRED"
: > "$FLOG"
cli --context fx discover
rc_is "a 2 MiB credentials.toml is refused" 2
eq "nothing was sent with the oversized credentials file" 0 "$(hits $P1)"
rm -rf "$CFGDIR"
STDIN_DATA="$TOK_FX"$'\n' cli context add fx --url "http://127.0.0.1:$P1" --token-stdin --use; unset STDIN_DATA

say "server text cannot forge a restact: line on stderr"
fmode baddecode
cli discover
rc_is "a discovery document that does not decode" 5
if printf '%s\n' "$ERR" | grep -q '^restact: discover OK'; then bad "a server string started a forged 'restact: discover OK' line"; else ok "no forged 'restact: discover OK' line"; fi
case "$ERR" in *restact:*) ok "the decode error itself is still reported on stderr (the intercept fired)" ;; *) bad "no restact: error on stderr: $ERR" ;; esac
if printf '%s' "$ERR" | LC_ALL=C grep -q $'\xe2\x80\xae'; then bad "U+202E reached stderr through the decode error"; else ok "no U+202E on stderr"; fi
fmode problem-forge
cli discover
rc_is "a 500 Problem with a multi-line detail" 1
case "$ALL" in *line1*) ok "the detail text is still shown (the intercept fired)" ;; *) bad "the detail is not shown: $ALL" ;; esac
if printf '%s\n' "$ALL" | grep -q '^restact: forged'; then bad "a Problem detail line started a forged 'restact: forged' line"; else ok "no forged 'restact: forged' line"; fi
fmode ok

say "--json=true and --json=false are seen by the argv pre-scan"
cli --json=true frobnicate
rc_is "--json=true with an unknown subcommand" 2
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["error"]["exit"] == 2'; then ok "--json=true: the usage error is a JSON envelope on stdout"; else bad "--json=true usage error: stdout was: $(printf '%s' "$OUT" | head -c 200)"; fi

# ---- 3c. T7 commands (deploy, call, ls, get, put, rm) against the recording fixture (restact#486) --
# Mode `rec` is a recording server: every request lands in $RLOG as JSON (method, path, query,
# headers, body hash). Mode `h-<m>` serves the same discovery document and then the hostile mode <m>
# for every other path, so a hostile answer reaches the command itself and not its discovery read.
# $CTRL.disc picks the discovery variant: full (default), nolist, noprefix, nocond, nodeploy, noquery, withpy.
T7="$TMP/t7"; mkdir -p "$T7"
printf 'function invoke(i){ return "x"; }\n' > "$T7/v.js"
printf 'def invoke(i):\n    return "x"\n' > "$T7/v.py"
printf 'puts 1\n' > "$T7/v.rb"
printf '\0asm\1\0\0\0' > "$T7/v.wasm"
printf '{"title":"hello","kind":"note"}' > "$T7/data.json"
# Readable by everybody, so a refused write or deploy says so instead of hiding the object.
printf '%s' '{"title":"hello","kind":"note","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}' > "$T7/open.json"
printf 'plain note\n' > "$T7/note.txt"
(printf '\0\377'; head -c 3000 /dev/urandom) > "$T7/bin.dat"
fdisc() { printf '%s' "$1" > "$CTRL.disc"; }
# rq OP METHOD PATHPREFIX [FIELD]: OP count | last (FIELD: path, q:KEY, h:NAME, sha, len, body). The last
# matching request to the fixture's main port; "<none>" when there is none or the field is absent.
rq() {
  python3 -I -c '
import sys, json, base64
op, method, prefix = sys.argv[3], sys.argv[4], sys.argv[5]
field = sys.argv[6] if len(sys.argv) > 6 else ""
recs = []
try:
    for line in open(sys.argv[1]):
        r = json.loads(line)
        r["path"] = r["path"].replace("%3A", ":").replace("%3a", ":")
        if r["port"] == int(sys.argv[2]) and (not method or r["method"] == method) and r["path"].startswith(prefix):
            recs.append(r)
except OSError:
    pass
if op == "count":
    print(len(recs)); sys.exit(0)
if not recs:
    print("<none>"); sys.exit(0)
r = recs[0] if op == "first" else recs[-1]
if field == "path": v = r["path"]
elif field.startswith("q:"): v = (r["query"].get(field[2:]) or [None])[0]
elif field.startswith("h:"): v = r["headers"].get(field[2:])
elif field.startswith("hn:"): v = r["hn"].get(field[3:], 0)
elif field == "body": v = base64.b64decode(r["body"]).decode("utf-8", "replace")
else: v = r.get(field)
print("<none>" if v is None else v)' "$RLOG" "$P1" "$@"
}
rcount() { rq count "$1" "$2"; }
rlast()  { rq last "$1" "$2" "$3"; }
sha_of() { sha256sum "$1" | cut -d' ' -f1; }
# A usage refusal that is the CLI's own: exit 2, and not clap rejecting an unknown subcommand.
own_usage() {
  if [ "$RC" = 2 ] && ! printf '%s' "$ERR" | grep -qE 'unrecognized subcommand|unexpected argument .* found'; then ok "$1 (exit 2)"
  else bad "$1: wanted the command's own exit 2, got $RC; stderr: $(printf '%s' "$ERR" | head -c 200)"; fi
}
# A failure that is the command's own, not clap rejecting an unknown subcommand.
fails_own() {
  if [ "$RC" != 0 ] && ! printf '%s' "$ERR" | grep -qE 'unrecognized subcommand'; then ok "$1 (exit $RC)"
  else bad "$1: wanted a failure of the command itself, got exit $RC; stderr: $(printf '%s' "$ERR" | head -c 200)"; fi
}
unsent() { # unsent LABEL METHOD PATHPREFIX BEFORE
  [ "$(rcount "$2" "$3")" = "$4" ] && ok "$1" || bad "$1: a $2 $3 request was sent"
}
# A terminal for the command: stdin, stdout and stderr are a pty. ptycli INPUT [NAME=VAL]... ARGS...
# sets RC and OUT (the transcript) and ERR to the same text.
PTY_PY='
import os, pty, sys, select, time, json, signal
inp, env, cli = sys.argv[1], json.loads(sys.argv[2]), sys.argv[3]
pid, fd = pty.fork()
if pid == 0:
    os.execve(cli, [cli] + sys.argv[4:], env)
try:
    os.write(fd, inp.encode())
except OSError:
    pass
out, end = b"", time.monotonic() + 30
while time.monotonic() < end:
    r, _, _ = select.select([fd], [], [], 1)
    if r:
        try:
            d = os.read(fd, 65536)
        except OSError:
            break
        if not d:
            break
        out += d
else:
    os.kill(pid, signal.SIGKILL)
sys.stdout.buffer.write(out)
_, st = os.waitpid(pid, 0)
sys.exit(os.waitstatus_to_exitcode(st))'
# Mixed terminals: ptymix STDIN STDOUT STDERR INPUT [NAME=VAL]... ARGS... where each of the three is `pty`
# or (stdin) `pipe` / (stdout, stderr) `file`. INPUT is written to the stdin (the pty, or the pipe, which is then
# closed). OUT/ERR/ALL are the pty transcript (CRs stripped); POUT / PERR hold what was redirected to files.
PTYMIX_PY='
import os, pty, sys, select, time, json, subprocess, signal
sin, sout, serr, inp, outf, errf, env, cli = sys.argv[1:9]
env = json.loads(env)
master, slave = pty.openpty()
fo = open(outf, "wb") if sout == "file" else None
fe = open(errf, "wb") if serr == "file" else None
p = subprocess.Popen([cli] + sys.argv[9:], env=env,
                     stdin=subprocess.PIPE if sin == "pipe" else slave,
                     stdout=fo if fo else slave, stderr=fe if fe else slave, close_fds=True)
os.close(slave)
if sin == "pipe":
    try:
        p.stdin.write(inp.encode()); p.stdin.close()
    except OSError:
        pass
else:
    os.write(master, inp.encode())
out, end = b"", time.monotonic() + 30
while time.monotonic() < end:
    r, _, _ = select.select([master], [], [], 1)
    if r:
        try:
            d = os.read(master, 65536)
        except OSError:
            break
        if not d:
            break
        out += d
    elif p.poll() is not None:
        break
else:
    p.kill()
p.wait()
sys.stdout.buffer.write(out)
sys.exit(p.returncode)'
ptymix() {
  local sin="$1" sout="$2" serr="$3" input="$4"; shift 4
  local -A E=([PATH]="$PATH" [HOME]="$HOMED" [RESTACT_CONFIG]="$CFG")
  while [[ "${1:-}" == [A-Za-z]*=* ]]; do E[${1%%=*}]="${1#*=}"; shift; done
  local ej; ej="$(for k in "${!E[@]}"; do printf '%s\0%s\0' "$k" "${E[$k]}"; done | python3 -I -c '
import sys, json
p = sys.stdin.buffer.read().split(b"\0")[:-1]
print(json.dumps({p[i].decode(): p[i+1].decode() for i in range(0, len(p), 2)}))')"
  : > "$TMP/pty.stdout"; : > "$TMP/pty.stderr"
  python3 -I -c "$PTYMIX_PY" "$sin" "$sout" "$serr" "$input" "$TMP/pty.stdout" "$TMP/pty.stderr" "$ej" "$CLI" "$@" >"$TMP/pty.out" 2>/dev/null; RC=$?
  OUT="$(tr -d '\r' < "$TMP/pty.out")"; ERR="$OUT"; ALL="$OUT"
  POUT="$(cat "$TMP/pty.stdout")"; PERR="$(cat "$TMP/pty.stderr")"
}
ptycli() {
  local input="$1"; shift
  local -A E=([PATH]="$PATH" [HOME]="$HOMED" [RESTACT_CONFIG]="$CFG")
  while [[ "${1:-}" == [A-Za-z]*=* ]]; do E[${1%%=*}]="${1#*=}"; shift; done
  local ej; ej="$(for k in "${!E[@]}"; do printf '%s\0%s\0' "$k" "${E[$k]}"; done | python3 -I -c '
import sys, json
p = sys.stdin.buffer.read().split(b"\0")[:-1]
print(json.dumps({p[i].decode(): p[i+1].decode() for i in range(0, len(p), 2)}))')"
  python3 -I -c "$PTY_PY" "$input" "$ej" "$CLI" "$@" >"$TMP/pty.out" 2>/dev/null; RC=$?
  OUT="$(tr -d '\r' < "$TMP/pty.out")"; ERR="$OUT"; ALL="$OUT"
}

say "the T7 subcommands exist"
for c in deploy call ls get put rm; do
  cli "$c" --help
  if [ "$RC" = 0 ] && printf '%s' "$OUT" | grep -q "restact $c"; then ok "restact $c --help prints its usage"; else bad "restact $c --help: exit $RC; $(printf '%s' "$ERR" | head -c 120)"; fi
done
cli ls verbs --help
rc_is "restact ls verbs --help" 0
cli ls objects --help
rc_is "restact ls objects --help" 0

say "T7 deploy against a recording server (3.1)"
fmode rec; fdisc full; : > "$FLOG"; : > "$RLOG"
cli deploy "$T7/v.js" --verb docs:rec --kind function
rc_is "deploy a .js file" 0
eq "deploy: one POST /act/modules" 1 "$(rcount POST /act/modules)"
eq "deploy: the verb parameter" docs:rec "$(rlast POST /act/modules q:verb)"
eq "deploy: the kind parameter" function "$(rlast POST /act/modules q:kind)"
eq "deploy: .js is lang text/javascript" text/javascript "$(rlast POST /act/modules q:lang)"
eq "deploy: Content-Type is the language" text/javascript "$(rlast POST /act/modules h:content-type)"
eq "deploy: the body is the file" "$(sha_of "$T7/v.js")" "$(rlast POST /act/modules sha)"
eq "deploy: the stored token is sent" "Bearer $TOK_FX" "$(rlast POST /act/modules h:authorization)"
out_has "deploy: the result names the route" docs:rec
n="$(rcount POST /act/modules)"
cli deploy "$T7/v.js" --verb docs:def
rc_is "deploy without --kind is a usage error" 2
eq "deploy without --kind sends nothing" "$n" "$(rcount POST /act/modules)"
cli deploy "$T7/v.wasm" --verb docs:w --kind action
rc_is "deploy a .wasm file" 0
eq "deploy .wasm: no lang parameter (the body is a component)" "<none>" "$(rlast POST /act/modules q:lang)"
eq "deploy .wasm: Content-Type application/wasm" application/wasm "$(rlast POST /act/modules h:content-type)"
eq "deploy .wasm: the body is the file" "$(sha_of "$T7/v.wasm")" "$(rlast POST /act/modules sha)"
cli --json deploy "$T7/v.js" --verb docs:j --kind action
rc_is "deploy --json" 0
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert isinstance(d, dict)'; then ok "deploy --json: one JSON object on stdout"; else bad "deploy --json: $(printf '%s' "$OUT" | head -c 200)"; fi

say "deploy options map to the wire, and cannot inject others"
cli deploy "$T7/v.js" --verb docs:opt --kind action --calls docs:wc --produces text/html --description "d1" --exec public \
  --deny object --deny llm --fuel 1000 --mem-mb 16 --wall-ms 500 --runs-as owner
rc_is "deploy with every option" 0
for kv in verb=docs:opt kind=action calls=docs:wc produces=text/html description=d1 exec=public object=deny llm=deny fuel=1000 mem_mb=16 wall_ms=500 runs_as=owner; do
  eq "deploy option ${kv%%=*}" "${kv#*=}" "$(rlast POST /act/modules "q:${kv%%=*}")"
done
for cap in compose event; do
  cli deploy "$T7/v.js" --verb docs:cap --kind action --deny $cap
  eq "deploy --deny $cap" deny "$(rlast POST /act/modules "q:$cap")"
done
cli deploy "$T7/v.js" --verb docs:inj --kind action --description 'a&exec=public&verb=evil:x#frag'
rc_is "a description holding query syntax" 0
eq "the description is one value, percent-encoded" 'a&exec=public&verb=evil:x#frag' "$(rlast POST /act/modules q:description)"
eq "the description injected no exec parameter" "<none>" "$(rlast POST /act/modules q:exec)"
eq "the description did not replace the verb" docs:inj "$(rlast POST /act/modules q:verb)"
n0="$(rcount POST /act/modules)"
cli deploy "$T7/v.js" --verb docs:x --kind action --exec bogus;      own_usage "deploy --exec bogus is refused locally"
cli deploy "$T7/v.js" --verb docs:x --kind action --deny bogus;      own_usage "deploy --deny bogus is refused locally"
cli deploy "$T7/v.js" --verb docs:x --kind both;       own_usage "deploy --kind both is refused locally"
cli deploy "$T7/v.js" --verb docs:x --kind action --fuel many;       own_usage "deploy --fuel many is refused locally"
for r in 'a?b:c' 'a/../b:c' 'a#b:c' 'a%2fb:c' 'a/b:c d'; do
  cli deploy "$T7/v.js" --verb "$r" --kind action;                   own_usage "deploy --verb '$r' is refused locally"
done
cli deploy "$T7/nosuch.js" --verb docs:x --kind action;              own_usage "deploy of a missing file is refused locally"
rm -f "$T7/fifo.js"; mkfifo "$T7/fifo.js"
CLI_TMO=5 cli deploy "$T7/fifo.js" --verb docs:x --kind action;      own_usage "deploy of a FIFO is refused at once, not opened"
rm -f "$T7/fifo.js"
cli deploy "$T7/v.js" --verb docs:x --update --create-only; own_usage "deploy --update with --create-only is refused"
unsent "deploy: none of the refused runs sent a module" POST /act/modules "$n0"

say "deploy: languages, gates and --update / --create-only"
n0="$(rcount POST /act/modules)"
cli deploy "$T7/v.py" --verb docs:py --kind action
rc_is "a .py file the server does not accept is exit 3" 3
err_has "the refusal names the language" text/x-python
unsent "an unaccepted language sent nothing" POST /act/modules "$n0"
cli deploy "$T7/v.rb" --verb docs:rb --kind action
own_usage "an unknown extension is a usage error"
unsent "an unknown extension sent nothing" POST /act/modules "$n0"
cli --json deploy "$T7/v.py" --verb docs:py --kind action
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["error"]["exit"] == 3'; then ok "--json: the unsupported language is an envelope with exit 3"; else bad "--json envelope: $(printf '%s' "$OUT" | head -c 200)"; fi
fdisc withpy
cli deploy "$T7/v.py" --verb docs:py --kind action
rc_is "a .py file when the server accepts Python" 0
eq "deploy .py is lang text/x-python" text/x-python "$(rlast POST /act/modules q:lang)"
fdisc full
n0="$(rcount POST /act/modules)"
cli deploy "$T7/v.js" --verb docs:rec --update
rc_is "deploy --update" 0
eq "--update is one PUT of the verb's code" 1 "$(rcount PUT /act/docs:rec/code)"
eq "--update: Content-Type is the language" text/javascript "$(rlast PUT /act/docs:rec/code h:content-type)"
eq "--update: the body is the file" "$(sha_of "$T7/v.js")" "$(rlast PUT /act/docs:rec/code sha)"
eq "--update sent no POST" "$(rcount POST /act/modules)" "$n0"
eq "control: --update on 204 says updated" "updated docs:rec" "$OUT"
cli --json deploy "$T7/v.js" --verb docs:rec --update
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["action"] == "updated" and d["status"] == 204'; then ok "control: --json --update on 204 is action updated"; else bad "--json --update 204: $(printf '%s' "$OUT" | head -c 200)"; fi
touch "$CTRL.overinherited"
cli deploy "$T7/v.js" --verb docs:rec --update
eq "--update on 201 says the caller's own definition was created" "created docs:rec (your own definition, over the inherited verb)" "$OUT"
cli --json deploy "$T7/v.js" --verb docs:rec --update
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["action"] == "created" and d["status"] == 201'; then ok "--json --update on 201 is action created"; else bad "--json --update 201: $(printf '%s' "$OUT" | head -c 200)"; fi
rm -f "$CTRL.overinherited"
cli deploy "$T7/v.wasm" --verb docs:rec --update
eq "--update of a .wasm: Content-Type application/wasm" application/wasm "$(rlast PUT /act/docs:rec/code h:content-type)"
cli deploy "$T7/v.js" --verb docs:co --kind action --create-only
rc_is "deploy --create-only" 0
eq "--create-only sends If-None-Match: *" '*' "$(rlast POST /act/modules h:if-none-match)"
cli deploy "$T7/v.js" --verb docs:plain --kind action
eq "a plain deploy sends no If-None-Match" "<none>" "$(rlast POST /act/modules h:if-none-match)"
n1="$(rcount POST /act/modules)"
fdisc nocond
cli deploy "$T7/v.js" --verb docs:co --kind action --create-only
rc_is "--create-only without verb-conditional-requests is exit 3" 3
unsent "the gate fired before any write" POST /act/modules "$n1"
fdisc nodeploy
cli deploy "$T7/v.js" --verb docs:nd --kind action
rc_is "without verb-reference-deployment the request is still sent (absence is not proof)" 0
eq "...and it went out" "$((n1+1))" "$(rcount POST /act/modules)"
fmode h-s404; cli deploy "$T7/v.js" --verb docs:nd --kind action; rc_is "nodeploy and 404 is exit 3" 3
fmode h-s405; cli deploy "$T7/v.js" --verb docs:nd --kind action; rc_is "nodeploy and 405 is exit 3" 3
fmode h-s501; cli deploy "$T7/v.js" --verb docs:nd --kind action; rc_is "nodeploy and 501 is exit 3" 3
fdisc full
fmode h-s404; cli deploy "$T7/v.js" --verb docs:nd --kind action; rc_is "404 on deploy is exit 3 whatever discovery said" 3
fmode h-s404; cli deploy "$T7/v.js" --verb docs:nd --update; rc_is "GUARD (M3, already implemented): 404 on deploy --update is exit 3 (the code endpoint is absent)" 3
fmode h-s412; cli deploy "$T7/v.js" --verb docs:co --kind action --create-only
rc_is "--create-only on an existing verb (412) is exit 1" 1
cli --json deploy "$T7/v.js" --verb docs:co --kind action --create-only
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read())["error"]; assert d["exit"] == 1 and d["status"] == 412'; then ok "--json: the 412 envelope carries exit 1 and status 412"; else bad "412 envelope: $(printf '%s' "$OUT" | head -c 200)"; fi
fmode h-s401; cli deploy "$T7/v.js" --verb docs:x --kind action; rc_is "deploy 401 is exit 4" 4
fmode h-s403; cli deploy "$T7/v.js" --verb docs:x --kind action; rc_is "deploy 403 is exit 4" 4
fmode rec

say "call: the method comes from discovery (3.1)"
: > "$RLOG"
cli call docs:summarize
rc_is "call a function" 0
eq "a function is a GET" 1 "$(rcount GET /act/docs:summarize)"
eq "...and not a POST" 0 "$(rcount POST /act/docs:summarize)"
out_has "call prints the response body" called-GET
cli call jobs:run --input hello
rc_is "call an action" 0
eq "an action is a POST" 1 "$(rcount POST /act/jobs:run)"
eq "the --input body is sent" hello "$(rlast POST /act/jobs:run body)"
printf 'from a file' > "$T7/in.txt"
cli call jobs:run --input-file "$T7/in.txt"
eq "--input-file sends the file" "from a file" "$(rlast POST /act/jobs:run body)"
STDIN_DATA='from stdin' cli call jobs:run -
eq "'-' reads the input from stdin" "from stdin" "$(rlast POST /act/jobs:run body)"; unset STDIN_DATA
# --query is checked against the names the verb declares, so these two rows run on HTTP verbs that declare them.
fdisc http
cli call hooks:feed --query a=b --query c=d
eq "--query a=b" b "$(rlast GET /act/hooks:feed q:a)"
eq "--query c=d" d "$(rlast GET /act/hooks:feed q:c)"
cli call hooks:recv --query 'k=v&w=x' --input z
eq "a --query value with '&' is one value" 'v&w=x' "$(rlast POST /act/hooks:recv q:k)"
eq "...and injected no parameter" "<none>" "$(rlast POST /act/hooks:recv q:w)"
n0="$(rcount GET /act/hooks:feed)"; n1="$(rcount POST /act/hooks:recv)"
cli call hooks:feed --query zz=1
own_usage "--query with a name the verb does not declare is refused locally"
err_has "...the refusal names the name" zz
err_has "...and says nothing was sent" "nothing was sent"
cli call hooks:feed --query a=1 --query zz=1
own_usage "one undeclared name among declared ones refuses the whole call"
cli call hooks:quiet --query a=1
own_usage "--query on an HTTP verb that declares none is refused locally"
cli call docs:summarize --query a=b
own_usage "--query on a verb with no httpVerb is refused locally"
cli call hooks:recv --query access_token=t --input z
own_usage "--query access_token is refused locally, even on a verb that declares a star"
cli call hooks:recv --query _x=1 --input z
own_usage "--query with a _ name is refused locally, even on a verb that declares a star"
cli call hooks:recv --query input=x
own_usage "--query input on an action is refused locally"
cli call hooks:feed --query access_token=t --get
own_usage "--query access_token is refused locally on a forced method too"
cli call hooks:recv --query anything=1 --input z
rc_is "a star verb takes any other name" 0
eq "...and it was sent" 1 "$(rlast POST /act/hooks:recv q:anything)"
unsent "none of the refused calls sent a function call" GET /act/hooks:feed "$n0"
[ "$(rcount POST /act/hooks:recv)" = "$((n1 + 1))" ] && ok "none of the refused calls sent an action call" || bad "a refused --query call reached the host: $(rcount POST /act/hooks:recv) POSTs, wanted $((n1 + 1))"
fdisc full
cli call docs:summarize --accept text/plain
eq "--accept" text/plain "$(rlast GET /act/docs:summarize h:accept)"
cli call jobs:run --idempotency-key key-123 --input z
eq "--idempotency-key" key-123 "$(rlast POST /act/jobs:run h:idempotency-key)"
cli call jobs:run --get
eq "--get overrides an action" 1 "$(rcount GET /act/jobs:run)"
n0="$(rcount POST /act/docs:summarize)"
cli call docs:summarize --post
eq "--post overrides a function" "$((n0+1))" "$(rcount POST /act/docs:summarize)"
cli call docs:summarize -o "$T7/call.out"
rc_is "call -o FILE" 0
eq "-o FILE holds the body" called-GET "$(cat "$T7/call.out")"
eq "-o FILE: stdout stays empty" "" "$OUT"
cli --json call docs:summarize
rc_is "call --json" 0
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; json.loads(sys.stdin.read())'; then ok "call --json: one JSON document on stdout"; else bad "call --json: $(printf '%s' "$OUT" | head -c 200)"; fi

say "call: {id} routes and an unknown kind"
cli call 'docs/{id}:read'
rc_is "call a wildcard route as written" 0
p="$(rlast GET /act/docs/ path)"
case "$p" in /act/docs/%7Bid%7D:read|/act/docs/%7Bid%7D%3Aread) ok "the braces are percent-encoded once on the wire ($p)" ;; *) bad "wire path was '$p'" ;; esac
: > "$RLOG"
cli call /docs/42:read
rc_is "M7: call /docs/42:read (a leading slash) resolves like docs/42:read" 0
eq "M7: ...as a GET of the same path" 1 "$(rcount GET /act/docs/42)"
cli call docs//42:rebuild --input x
rc_is "M7: call docs//42:rebuild (an empty segment) resolves like docs/42:rebuild" 0
eq "M7: ...as a POST of the same path" 1 "$(rcount POST /act/docs/42)"
: > "$RLOG"  # the M7 rows above sent a POST to this path; the next count starts clean
cli call docs/42:read
eq "a concrete instance of a function template is a GET" /act/docs/42:read "$(rlast GET /act/docs/42 path | sed 's/%3A/:/')"
cli call docs/42:rebuild --input x
eq "a concrete instance of an action template is a POST" 1 "$(rcount POST /act/docs/42)"
n0="$(rcount "" /act/amb)"
cli call amb/x:go
own_usage "an ambiguous kind without an override"
err_has "the refusal points at --get and --post" --get
cli call nosuch:thing
own_usage "a route discovery does not list, without an override"
unsent "neither was sent" "" /act/amb "$n0"
eq "the unknown route was not sent" 0 "$(rcount "" /act/nosuch)"
cli call nosuch:thing --post
rc_is "an unlisted route with --post is sent" 0
eq "...as a POST" 1 "$(rcount POST /act/nosuch)"
cli call docs:summarize --get --post;                    own_usage "--get with --post"
cli call jobs:run --input a --input-file "$T7/in.txt";   own_usage "--input with --input-file"
for r in 'a/../b:c' 'a?x:c' 'a#x:c' 'a%2fb:c'; do
  cli call "$r" --post;                                  own_usage "call '$r' is refused locally"
done
eq "no refused call was sent" 0 "$(rcount "" /act/a)"

say "ls verbs and ls objects"
n0="$(rcount GET /act)"
cli ls verbs
rc_is "ls verbs" 0
for r in docs:summarize jobs:run 'docs/{id}:read'; do out_has "ls verbs lists $r" "$r"; done
out_has "ls verbs shows the kind" function
cli ls verbs jobs
rc_is "ls verbs PREFIX" 0
out_has "ls verbs PREFIX keeps the match" jobs:run
case "$OUT" in *docs:summarize*) bad "ls verbs PREFIX shows a verb outside the prefix" ;; *) ok "ls verbs PREFIX drops the others" ;; esac
cli --json ls verbs
rc_is "ls verbs --json" 0
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert "jobs:run" in json.dumps(d)'; then ok "ls verbs --json: one JSON document with the routes"; else bad "ls verbs --json: $(printf '%s' "$OUT" | head -c 200)"; fi
eq "ls verbs reads discovery only" 0 "$(( $(rcount GET /act) - n0 ))"
: > "$RLOG"
cli ls objects
rc_is "ls objects" 0
for r in a/1 a/2 a/3; do out_has "ls objects follows nextPageToken to $r" "$r"; done
eq "ls objects made two list requests" 2 "$(rcount GET /act)"
eq "...the second with the token" T1 "$(rlast GET /act q:pageToken)"
: > "$RLOG"
cli ls objects --limit 2
rc_is "ls objects --limit 2" 0
out_has "--limit 2 shows a/1" a/1; out_has "--limit 2 shows a/2" a/2
case "$OUT" in *a/3*) bad "--limit 2 shows a third entry" ;; *) ok "--limit 2 stops at two entries" ;; esac
eq "--limit 2 needed one request" 1 "$(rcount GET /act)"
: > "$RLOG"
cli ls objects --limit 3
case "$OUT" in *a/3*) ok "--limit 3 reaches the second page" ;; *) bad "--limit 3 lacks a/3" ;; esac
cli ls objects --prefix 'ws/7/' --filter kind=note
eq "--prefix is sent" 'ws/7/' "$(rlast GET /act q:prefix)"
eq "--filter is sent" kind=note "$(rlast GET /act q:filter)"
cli --json ls objects
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert "a/3" in json.dumps(d)'; then ok "ls objects --json: one JSON document with every page"; else bad "ls objects --json: $(printf '%s' "$OUT" | head -c 200)"; fi
fdisc noquery; n0="$(rcount GET /act)"
cli ls objects --filter kind=note
rc_is "GUARD (already implemented): --filter without object-query is exit 3" 3
unsent "GUARD: ...and no listing was requested" GET /act "$n0"
cli ls objects
rc_is "GUARD: ls objects without --filter still works there" 0
fdisc full
: > "$RLOG"
cli ls objects --limit 150
eq "GUARD: pageSize is min(limit,100) on the wire (150 -> 100)" 100 "$(rlast GET /act q:pageSize)"
cli ls objects --limit 5
eq "GUARD: pageSize is the limit below 100 (5)" 5 "$(rlast GET /act q:pageSize)"
cli ls objects
eq "GUARD: no --limit sends no pageSize" "<none>" "$(rlast GET /act q:pageSize)"
# I1: a total byte budget across pages (--max-bytes), and a repeated token.
fmode h-pages-endless; : > "$RLOG"
CLI_TMO=60 cli ls objects --max-bytes 20000
rc_is "GUARD (I1): an endless listing of fresh tokens ends in exit 5 (by the byte budget)" 5
err_has "I1: ...with the larger-than-max-bytes message" "larger than --max-bytes"
np="$(rcount GET /act)"
[ "$np" -ge 1 ] && ok "GUARD (I1): the endless-pages fixture was reached ($np requests)" || bad "I1: the pages-endless intercept did not fire"
[ "$np" -le 10 ] && ok "I1: ...after a bounded number of requests ($np)" || bad "I1: $np list requests for a 20000-byte budget of 9000-byte pages"
: > "$RLOG"
CLI_TMO=60 cli --json ls objects --max-bytes 20000
rc_is "GUARD (I1): an endless listing ends in exit 5 under --json too" 5
fmode h-pages-repeat; : > "$RLOG"
CLI_TMO=60 cli ls objects
rc_is "GUARD (already implemented): a repeated page token is exit 5" 5
[ "$(rcount GET /act)" -ge 2 ] && ok "GUARD: ...the repeat fixture was reached" || bad "GUARD: the pages-repeat intercept did not fire"
[ "$(rcount GET /act)" -le 3 ] && ok "GUARD: ...and it stopped at once" || bad "GUARD: the repeated token was followed"
fmode rec; : > "$RLOG"
cli ls objects --max-bytes 20000
rc_is "GUARD: a small listing fits the --max-bytes budget" 0
# M4: a listed path holding ESC and U+202E is neutralised.
fmode h-evilobj
cli ls objects
rc_is "GUARD (M4): a listing with a hostile path lists" 0
out_has "GUARD (M4): ...the visible part of the path is there" "x/"
has_ctl "$ALL" && bad "M4: ls objects: control bytes from a path reached the output" || ok "GUARD (M4): ls objects: ESC in a path is neutralised"
case "$ALL" in *$'\xe2\x80\xae'*) bad "GUARD (M4): ls objects: U+202E reached the output" ;; *) ok "GUARD (M4): ls objects: U+202E in a path is neutralised" ;; esac
fmode rec
fdisc nolist; n0="$(rcount GET /act)"
cli ls objects;                       rc_is "ls objects without object-listing is exit 3" 3
cli ls objects --prefix 'a/';         rc_is "ls objects --prefix without object-listing is exit 3" 3
unsent "...before any list request" GET /act "$n0"
fdisc noprefix
cli ls objects --prefix 'a/';         rc_is "ls objects --prefix without object-listing-prefix is exit 3" 3
unsent "...and sent nothing" GET /act "$n0"
cli ls objects;                       rc_is "ls objects without a prefix still works there" 0
fdisc full

say "get, put and rm against the recording server"
: > "$RLOG"
cli get docs/a
rc_is "get" 0
eq "get is a GET of /act/PATH" 1 "$(rcount GET /act/docs/a)"
out_has "get prints the body" '"k":"v"'
cli get docs:summarize/policy
eq "get passes a verb property through" /act/docs:summarize/policy "$(rlast GET /act/docs:summarize path | sed 's/%3A/:/')"
cli put docs/a "$T7/data.json"
rc_is "put a .json file" 0
eq "put: one PUT" 1 "$(rcount PUT /act/docs/a)"
eq "put: .json is application/json" application/json "$(rlast PUT /act/docs/a h:content-type)"
eq "put: the body is the file" "$(sha_of "$T7/data.json")" "$(rlast PUT /act/docs/a sha)"
eq "put: the stored token is sent" "Bearer $TOK_FX" "$(rlast PUT /act/docs/a h:authorization)"
cli put docs/a "$T7/bin.dat"
eq "put: any other extension is application/octet-stream" application/octet-stream "$(rlast PUT /act/docs/a h:content-type)"
eq "put: binary bytes are sent unchanged" "$(sha_of "$T7/bin.dat")" "$(rlast PUT /act/docs/a sha)"
cli put docs/a "$T7/note.txt" --content-type text/plain
eq "put --content-type" text/plain "$(rlast PUT /act/docs/a h:content-type)"
STDIN_DATA='{"s":1}' cli put docs/a -; unset STDIN_DATA
eq "put - reads the body from stdin" '{"s":1}' "$(rlast PUT /act/docs/a body)"
eq "GUARD: put - with JSON on stdin is application/octet-stream (the body is not sniffed)" application/octet-stream "$(rlast PUT /act/docs/a h:content-type)"
STDIN_DATA='{"s":3}' cli put docs/a - --content-type application/json; unset STDIN_DATA
eq "GUARD: put - --content-type is honoured" application/json "$(rlast PUT /act/docs/a h:content-type)"
n0="$(rcount PUT /act/docs/a)"
STDIN_DATA='{"s":2}' cli put docs/a; unset STDIN_DATA
rc_is "M10: put PATH with no FILE reads stdin" 0
eq "M10: ...one PUT was sent" "$((n0+1))" "$(rcount PUT /act/docs/a)"
eq "M10: ...with the stdin body" '{"s":2}' "$(rlast PUT /act/docs/a body)"
eq "M10: ...as application/octet-stream" application/octet-stream "$(rlast PUT /act/docs/a h:content-type)"
STDIN_DATA='{"s":4}' cli put docs/a --content-type application/json; unset STDIN_DATA
eq "M10: put PATH with no FILE honours --content-type" application/json "$(rlast PUT /act/docs/a h:content-type)"
# M1: --max-bytes at u64::MAX must not overflow.
STDIN_DATA='big' cli --max-bytes 18446744073709551615 put docs/a -; unset STDIN_DATA
rc_is "M1: put - with --max-bytes u64::MAX does not panic" 0
eq "M1: ...and sent the body" big "$(rlast PUT /act/docs/a body)"
STDIN_DATA='big2' cli --max-bytes 18446744073709551615 call jobs:run -; unset STDIN_DATA
rc_is "M1: call - with --max-bytes u64::MAX does not panic" 0
cli --max-bytes 18446744073709551615 put docs/a "$T7/note.txt"
rc_is "GUARD: put FILE with --max-bytes u64::MAX" 0
# M2: a file over --max-bytes is refused locally and nothing is sent.
n0="$(rcount PUT /act/docs/a)"
cli --max-bytes 10 put docs/a "$T7/data.json"
own_usage "GUARD: a file over --max-bytes is refused locally"
err_has "GUARD: ...naming the cap" "larger than --max-bytes"
eq "GUARD: ...nothing was sent" "$n0" "$(rcount PUT /act/docs/a)"
cli --help
all_has "M2: --help describes --max-bytes as capping request and response bodies" "request and response"
cli put docs/a "$T7/data.json" --if-match '"abc"'
eq "put --if-match" '"abc"' "$(rlast PUT /act/docs/a h:if-match)"
cli rm docs/a --yes
rc_is "rm an object with --yes" 0
eq "rm: one DELETE of the object" 1 "$(rcount DELETE /act/docs/a)"
cli rm docs:rec --yes
rc_is "rm a route with --yes" 0
eq "rm ROUTE:VERB deletes the verb's code" /act/docs:rec/code "$(rlast DELETE /act/docs:rec path | sed 's/%3A/:/')"
n0="$(rcount DELETE /act)"
cli rm docs/b
own_usage "rm without --yes and without a terminal"
err_has "...and says what to pass" --yes
err_has "I2: ...naming stdin, not stdout" "pass --yes when stdin is not a terminal"
unsent "...and deleted nothing" DELETE /act "$n0"
cli rm docs:rec
own_usage "rm of a verb without --yes and without a terminal"
unsent "...and removed no verb" DELETE /act "$n0"
n0="$(rcount "" "")"
for bad_path in '../x' 'a/../b' 'a/./b' 'a?b' 'a#b' 'a%2e%2e/b' 'a%2fb' 'a\b'; do
  cli get "$bad_path";            own_usage "get '$bad_path' is refused locally"
  cli put "$bad_path" "$T7/data.json"; own_usage "put '$bad_path' is refused locally"
  cli rm "$bad_path" --yes;       own_usage "rm '$bad_path' is refused locally"
done
cli put docs/a "$T7/nosuch.json";  own_usage "put of a missing file is refused locally"
unsent "GUARD (M4): no refused get, put or rm reached the wire (every path counted)" "" "" "$n0"
# An ad-hoc target takes no stored token (3.3), for every new command.
: > "$RLOG"
cli --url "http://127.0.0.1:$P1" put docs/a "$T7/data.json";   eq "put to an ad-hoc target: sent, without the stored token" "1 <none>" "$(rcount PUT /act/docs/a) $(rlast PUT /act/docs/a h:authorization)"
cli --url "http://127.0.0.1:$P1" rm docs/a --yes;              eq "rm to an ad-hoc target: sent, without the stored token" "1 <none>" "$(rcount DELETE /act/docs/a) $(rlast DELETE /act/docs/a h:authorization)"
cli --url "http://127.0.0.1:$P1" get docs/a;                   eq "get from an ad-hoc target: sent, without the stored token" "1 <none>" "$(rcount GET /act/docs/a) $(rlast GET /act/docs/a h:authorization)"
cli --url "http://127.0.0.1:$P1" call jobs:run --input x;      eq "call on an ad-hoc target: sent, without the stored token" "1 <none>" "$(rcount POST /act/jobs:run) $(rlast POST /act/jobs:run h:authorization)"
cli --url "http://127.0.0.1:$P1" deploy "$T7/v.js" --verb docs:x --kind action; eq "deploy to an ad-hoc target: sent, without the stored token" "1 <none>" "$(rcount POST /act/modules) $(rlast POST /act/modules h:authorization)"
cli RESTACT_TOKEN=env-t7-token --url "http://127.0.0.1:$P1" put docs/a "$T7/data.json"
eq "put to an ad-hoc target: RESTACT_TOKEN is sent" "Bearer env-t7-token" "$(rlast PUT /act/docs/a h:authorization)"

say "404 on a verb property, the code endpoint and a plain get (M3, M6)"
fmode h-s404; fdisc full
cli get docs:summarize/policy
rc_is "GUARD (M3, already implemented): get of a verb property under 404 is exit 3 (the property is not there)" 3
cli get docs:summarize
rc_is "M6: get docs:summarize (no property segment) under 404 is exit 1" 1
cli get docs/a
rc_is "GUARD: get of an object under 404 is exit 1" 1
cli rm docs:rec --yes
rc_is "GUARD (M3, already implemented): rm of a verb under 404 is exit 3 (the code endpoint is absent)" 3
cli rm docs/a --yes
rc_is "GUARD: rm of an object under 404 is exit 1" 1
fmode rec

say "--json on call and get: {status, contentType, body | bodyBase64} (M8)"
fmode rec
cli --json get docs/a
rc_is "GUARD (M8): get --json of a JSON body" 0
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["status"] == 200 and d["body"] == {"k":"v"} and "bodyBase64" not in d'; then ok "GUARD: get --json carries a JSON body as body"; else bad "M8: get --json JSON shape: $(printf '%s' "$OUT" | head -c 200)"; fi
cli --json call docs:summarize
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["status"] == 200 and d["contentType"].startswith("text/plain") and d["body"] == "called-GET" and "bodyBase64" not in d'; then ok "GUARD: call --json carries UTF-8 text as body"; else bad "M8: call --json text shape: $(printf '%s' "$OUT" | head -c 200)"; fi
fmode h-bin-body
for cmd in "get docs/a" "call jobs:run --input x"; do
  cli --json $cmd
  rc_is "GUARD (M8): $cmd --json of a binary body" 0
  if printf '%s' "$OUT" | python3 -I -c '
import sys, json, base64
d = json.loads(sys.stdin.read())
assert d["status"] == 200 and d["contentType"] == "application/octet-stream"
assert "body" not in d, "body must be absent for binary"
assert base64.b64decode(d["bodyBase64"]) == b"\x00\x01\x02\xff\x1b[2JBODYMARK7"'; then ok "M8: $cmd --json: bodyBase64 holds the bytes, no nested base64 object"; else bad "M8: $cmd --json binary shape: $(printf '%s' "$OUT" | head -c 200)"; fi
done
fmode rec

say "get, rm and -o on a terminal (3.4)"
fmode rec
ptycli "" get docs/a
rc_is "get of text on a terminal" 0
out_has "...prints the body" '"k":"v"'
fmode h-bin-body; : > "$RLOG"
ptycli "" get docs/a
own_usage "get of binary on a terminal without -o is refused"
all_has "...and names -o" -o
case "$OUT" in *BODYMARK7*) bad "binary bytes reached the terminal" ;; *) ok "...no body bytes reached the terminal" ;; esac
ptycli "" call jobs:run --input x
own_usage "call of binary on a terminal without -o is refused"
ptycli "" get docs/a -o "$T7/tty-bin.out"
rc_is "get -o FILE of binary on a terminal" 0
eq "...the file is the body, unsanitized" "$(printf '\000\001\002\377\033[2JBODYMARK7' | sha256sum | cut -d' ' -f1)" "$(sha_of "$T7/tty-bin.out")"
cli get docs/a
rc_is "get of binary with stdout redirected" 0
eq "...writes the body as it is" "$(printf '\000\001\002\377\033[2JBODYMARK7' | sha256sum | cut -d' ' -f1)" "$(sha256sum "$TMP/stdout" | cut -d' ' -f1)"
fmode h-ansi-body
ptycli "" get docs/a
rc_is "get of text with escapes on a terminal" 0
out_has "...the text is there" hello
has_ctl "$OUT" && bad "get on a terminal: control bytes reached the screen" || ok "get on a terminal: the escapes are sanitized"
ptycli "" call jobs:run --input x
rc_is "GUARD (M4): call of text with escapes on a terminal" 0
out_has "GUARD (M4): ...the text is there" hello
has_ctl "$OUT" && bad "call on a terminal: control bytes reached the screen" || ok "call on a terminal: the escapes are sanitized"
cli get docs/a
eq "get with stdout redirected: the body as it is" "$(printf 'hello \033[31mred\033]0;pwned\007 \302\233C1 end\n' | sha256sum | cut -d' ' -f1)" "$(sha256sum "$TMP/stdout" | cut -d' ' -f1)"
cli get docs/a -o "$T7/ansi.out"
eq "get -o FILE: the body as it is" "$(printf 'hello \033[31mred\033]0;pwned\007 \302\233C1 end\n' | sha256sum | cut -d' ' -f1)" "$(sha_of "$T7/ansi.out")"
fmode rec; : > "$RLOG"
ptycli $'n\n' rm docs/a
fails_own "rm on a terminal: answering n does not succeed"
rc_is "I2: a declined prompt is a user abort, exit 2" 2
all_has "GUARD (I2): ...the prompt was shown" "Remove docs/a?"
eq "...and sent no DELETE" 0 "$(rcount DELETE /act/docs/a)"
ptycli $'\n' rm docs/a
rc_is "I2: an empty answer declines, exit 2" 2
eq "I2: ...and sent no DELETE" 0 "$(rcount DELETE /act/docs/a)"
ptycli $'y\n' rm docs/a
rc_is "rm on a terminal: answering y" 0
eq "...sends the DELETE" 1 "$(rcount DELETE /act/docs/a)"
# I2: the prompt needs stdin AND stderr to be terminals; it goes to stderr, the answer comes from stdin.
: > "$RLOG"
ptymix pipe pty pty $'y\n' rm docs/a
rc_is "I2: stdin a pipe carrying y, stdout and stderr on a terminal, no --yes: exit 2" 2
all_has "I2: ...says to pass --yes when stdin is not a terminal" "pass --yes when stdin is not a terminal"
eq "I2: ...and no DELETE was sent (the piped y was not taken as consent)" 0 "$(rcount DELETE /act/docs/a)"
: > "$RLOG"
ptymix pty file file $'y\n' rm docs/a
rc_is "GUARD (I2): stderr redirected (stdin and stdout on a terminal), no --yes: exit 2" 2
eq "GUARD (I2): ...and no DELETE was sent" 0 "$(rcount DELETE /act/docs/a)"
: > "$RLOG"
ptymix pty file pty $'y\n' rm docs/a
rc_is "I2: stdout redirected to a file, stdin and stderr on a terminal: y deletes" 0
all_has "I2: ...the prompt was shown on the terminal (stderr)" "Remove docs/a?"
eq "I2: ...the DELETE was sent" 1 "$(rcount DELETE /act/docs/a)"
eq "GUARD (I2): ...and nothing went to the redirected stdout" "" "$POUT"
: > "$RLOG"
ptymix pty file pty $'n\n' rm docs/a
rc_is "GUARD (I2): stdout redirected, answering n: exit 2" 2
eq "GUARD (I2): ...and no DELETE was sent" 0 "$(rcount DELETE /act/docs/a)"

say "hostile server: every T7 command"
HOSTILE=(
  "deploy|deploy $T7/v.js --verb docs:h --kind function"
  "deploy-update|deploy $T7/v.js --verb docs:h --update"
  "call|call jobs:run --input x"
  "ls-objects|ls objects"
  "get|get docs/a"
  "put|put docs/a $T7/data.json"
  "rm|rm docs/a --yes"
  "history|history docs:h"
  "rollback|rollback docs:h --to 1 --yes"
  "admin-reset|admin reset --yes"
  "admin-checkpoint|admin checkpoint"
  "admin-reown|admin reown --from a --to b --path p --dry-run"
)
hcli() { local spec="$1"; shift; local a; read -ra a <<< "${spec#*|}"; cli "$@" "${a[@]}"; }
for spec in "${HOSTILE[@]}"; do
  nm="${spec%%|*}"
  fmode h-redirect; : > "$FLOG"
  hcli "$spec"
  rc_is "[$nm] a 3xx is exit 1" 1
  all_has "[$nm] the Location is reported" /landing
  eq "[$nm] the redirect target got no request, so no token" 0 "$(hits $P2)"
  [ "$(hits $P1)" -ge 1 ] && ok "[$nm] the command's own request reached the fixture (the intercept fired)" || bad "[$nm] only $(hits $P1) fixture request(s)"
  fmode h-s401; hcli "$spec"; rc_is "[$nm] 401 is exit 4" 4
  fmode h-s403; hcli "$spec"; rc_is "[$nm] 403 is exit 4" 4
  fmode h-s500; hcli "$spec"; rc_is "[$nm] 500 is exit 1" 1
  fmode h-s500; hcli "$spec" --json
  if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read())["error"]; assert d["exit"] == 1 and d["status"] == 500'; then ok "[$nm] --json: one error envelope with exit 1 and status 500 on stdout"; else bad "[$nm] --json envelope: $(printf '%s' "$OUT" | head -c 200)"; fi
  fmode h-problem-ansi; hcli "$spec"
  rc_is "[$nm] a problem with escapes is exit 1" 1
  has_ctl "$ALL" && bad "[$nm] control bytes in the output" || ok "[$nm] the problem text is sanitized"
  all_has "[$nm] GUARD (M4): the sanitized problem detail was printed" "red"
  fmode h-problem-forge; hcli "$spec"
  all_has "[$nm] GUARD (M4): the forging detail was printed (its first line)" "line1"
  all_has "[$nm] GUARD (M4): ...and its second line, on a line that is not a restact: diagnostic" "forged"
  if printf '%s' "$ERR" | grep -q '^restact: forged'; then bad "[$nm] a problem detail forged a diagnostic line"; else ok "[$nm] a problem detail cannot start a line of its own"; fi
  for hm in huge chunked close; do
    fmode "h-$hm"; hcli "$spec" --max-bytes 100000
    rc_is "[$nm] a $hm body over --max-bytes is exit 5" 5
  done
  fmode h-trickle; hcli "$spec" --timeout 2
  rc_is "[$nm] a trickled body is cut at --timeout (exit 5)" 5
done
# h-* modes serve discovery normally; ls verbs only reads discovery, so redirect it there.
fmode redirect; : > "$FLOG"
cli ls verbs
rc_is "[ls-verbs] a 3xx on discovery is exit 1" 1
eq "[ls-verbs] the redirect target got nothing" 0 "$(hits $P2)"
fmode ansi
cli ls verbs
rc_is "[ls-verbs] a hostile discovery document lists" 0
has_ctl "$ALL" && bad "[ls-verbs] control bytes in the output" || ok "[ls-verbs] the output is sanitized"
fmode evilroute
cli ls verbs
if printf '%s' "$OUT" | grep -q '^features:  FAKE'; then bad "[ls-verbs] a route forged a line"; else ok "[ls-verbs] a route cannot start a forged line"; fi
fmode h-ansi-body
cli ls objects
has_ctl "$ALL" && bad "[ls-objects] control bytes in the output" || ok "[ls-objects] the output is clean"
fmode ok; fdisc full

# ---- 3d. T8 commands (history, rollback, events tail, admin) against the recording fixture (restact#486) --
# Mode `rec` also serves: GET .../history (hash triples below), GET .../code with ETag "code-N" (N in
# $CTRL.codetag; with $CTRL.race present the read bumps N, a concurrent --update), POST .../rollback (412
# unless If-Match is the current tag), POST /admin/reset|checkpoint|reown. Mode `hist-evil` is the same
# history with control bytes in a field. Mode `sse-<script>` serves discovery, then a scripted event stream
# (basic, multi, evil, bigline, bigevent, manysmall, drip, keepalive, redir, redir-reconnect, json, text, textframes);
# the scripts key on the Last-Event-ID the client sent. Discovery variants nohist, noevents, noreset,
# nocheckpoint and noreown drop one feature token each.
rpt() { printf "$1%.0s" $(seq 1 "$2"); }
CURH="cafe0000$(rpt 0 56)"; E1S="c0de1111$(rpt 1 56)"; E1R="ba5e0000$(rpt 0 56)"
E2H="aaaa2222$(rpt 2 56)"; E3H="aaaa3333$(rpt 3 56)"
jeq() { python3 -I -c 'import sys,json; sys.exit(0 if json.loads(sys.argv[1]) == json.loads(sys.argv[2]) else 1)' "$1" "$2" 2>/dev/null; }
rfirst() { rq first "$1" "$2" "$3"; }
# envjson [NAME=VAL]...: the default CLI environment plus the assignments, as one JSON object.
envjson() {
  local -A E=([PATH]="$PATH" [HOME]="$HOMED" [RESTACT_CONFIG]="$CFG")
  while [[ "${1:-}" == [A-Za-z]*=* ]]; do E[${1%%=*}]="${1#*=}"; shift; done
  for k in "${!E[@]}"; do printf '%s\0%s\0' "$k" "${E[$k]}"; done | python3 -I -c '
import sys, json
p = sys.stdin.buffer.read().split(b"\0")[:-1]
print(json.dumps({p[i].decode(): p[i+1].decode() for i in range(0, len(p), 2)}))'
}
# A long-running command that the test interrupts: sigtail_start BASE MARKER COUNT SECS [NAME=VAL]... ARGS...
# runs `restact ARGS` with stdout/stderr in BASE.out/.err, sends SIGINT once MARKER has appeared COUNT times
# in stdout (or kills it after SECS), and records its exit status in BASE.rc ("N nohit" when the marker never
# came). sigtail_finish BASE waits and sets RC (130 expected after SIGINT; a death by the signal is -2), OUT, ERR, ALL.
SIGPY='
import sys, json, time, signal, subprocess
base, marker, count, tmo, env, cli = sys.argv[1:7]
count = int(count); tmo = float(tmo); env = json.loads(env)
fo = open(base + ".out", "wb"); fe = open(base + ".err", "wb")
p = subprocess.Popen([cli] + sys.argv[7:], env=env, stdin=subprocess.DEVNULL, stdout=fo, stderr=fe)
end = time.monotonic() + tmo; hit = False
while time.monotonic() < end and p.poll() is None:
    try:
        n = open(base + ".out", "rb").read().count(marker.encode())
    except OSError:
        n = 0
    if n >= count:
        hit = True
        break
    time.sleep(0.1)
if p.poll() is None:
    if hit:
        p.send_signal(signal.SIGINT)
    else:
        p.kill()
    try:
        p.wait(10)
    except subprocess.TimeoutExpired:
        p.kill(); p.wait()
open(base + ".rc", "w").write("%d%s" % (p.returncode, "" if hit else " nohit"))'
SIGPID=
sigtail_start() {
  local base="$1" marker="$2" count="$3" secs="$4"; shift 4
  local ej envs=()
  while [[ "${1:-}" == [A-Za-z]*=* ]]; do envs+=("$1"); shift; done
  ej="$(envjson "${envs[@]}")"
  rm -f "$base.out" "$base.err" "$base.rc"
  python3 -I -c "$SIGPY" "$base" "$marker" "$count" "$secs" "$ej" "$CLI" "$@" >/dev/null 2>&1 &
  SIGPID=$!
}
sigtail_finish() {
  local base="$1" r
  wait "$SIGPID" 2>/dev/null; SIGPID=
  r="$(cat "$base.rc" 2>/dev/null)"; RC="${r%% *}"; [ -n "$RC" ] || RC=-1
  SIGNOHIT=; case "$r" in *nohit*) SIGNOHIT=1 ;; esac
  OUT="$(cat "$base.out" 2>/dev/null)"; ERR="$(cat "$base.err" 2>/dev/null)"; ALL="$OUT"$'\n'"$ERR"
}
sigtail_run() { local base="$1" marker="$2" count="$3" secs="$4"; shift 4; sigtail_start "$base" "$marker" "$count" "$secs" "$@"; sigtail_finish "$base"; }
SIG="$TMP/sig"

cli context use fx
say "the T8 subcommands exist"
for c in "history" "rollback" "events" "events tail" "admin" "admin reset" "admin checkpoint" "admin reown"; do
  cli $c --help
  if [ "$RC" = 0 ] && printf '%s' "$OUT" | grep -q "restact $c"; then ok "restact $c --help prints its usage"; else bad "restact $c --help: exit $RC; $(printf '%s' "$ERR" | head -c 120)"; fi
done

say "T8 gates: an absent feature token is exit 3 before any request is sent (3.1)"
fmode rec; : > "$RLOG"
fdisc nohist
cli history docs:rec;                            rc_is "history without verb-history is exit 3" 3
fails_own "history without verb-history"
cli rollback docs:rec --to 1 --yes;              rc_is "rollback without verb-history is exit 3" 3
eq "no history, code or rollback request was sent" "0 0 0" "$(rcount GET /act/docs:rec/history) $(rcount GET /act/docs:rec/code) $(rcount POST /act/docs:rec/rollback)"
fdisc noevents; : > "$RLOG"
cli events tail docs/room;                       rc_is "events tail without event-subscriptions is exit 3" 3
eq "no stream request was sent" 0 "$(rcount GET /act/docs/room)"
cli history docs:rec;                            rc_is "GUARD: history still works when only event-subscriptions is absent" 0
for v in "noreset|admin reset --yes|/admin/reset" "nocheckpoint|admin checkpoint|/admin/checkpoint" "noreown|admin reown --from bob --to carol --path ws/acme --dry-run|/admin/reown"; do
  IFS='|' read -r var cmd path <<< "$v"
  fdisc "$var"; : > "$RLOG"
  hcli "x|$cmd"; rc_is "[$var] '$cmd' is exit 3" 3
  eq "[$var] nothing was sent to $path" 0 "$(rcount POST $path)"
done
fdisc noreset; : > "$RLOG"
cli admin checkpoint;                            rc_is "GUARD: checkpoint works when only admin-reset is absent" 0
fdisc full

say "T8 history against the recording server"
fmode rec; fdisc full; : > "$RLOG"
cli history docs:rec
rc_is "history" 0
eq "history: one GET .../history, and nothing else for the verb" "1 1" "$(rcount GET /act/docs:rec/history) $(rcount '' /act/docs:rec)"
eq "history sends the context's stored token" "Bearer $TOK_FX" "$(rlast GET /act/docs:rec/history h:authorization)"
for h in cafe0000 c0de1111 aaaa2222 aaaa3333; do out_has "history lists $h" "$h"; done
out_has "history shows the deployer" alice
rowidx() { printf '%s\n' "$OUT" | awk -v k="$1" 'index($0,k){print $1; exit}'; }
eq "history: the newest superseded version is row 1" 1 "$(rowidx c0de1111)"
eq "history: the next is row 2" 2 "$(rowidx aaaa2222)"
eq "history: the oldest is row 3" 3 "$(rowidx aaaa3333)"
cli --json history docs:rec
if printf '%s' "$OUT" | E2H="$E2H" E1S="$E1S" python3 -I -c '
import sys, os, json
d = json.loads(sys.stdin.read())
t = json.dumps(d)
assert os.environ["E1S"] in t and os.environ["E2H"] in t and "cafe0000" in t'; then ok "history --json is one document carrying the versions"; else bad "history --json: $(printf '%s' "$OUT" | head -c 200)"; fi
cli --url "http://127.0.0.1:$P1" history docs:rec
eq "history to an ad-hoc target: no stored token" "<none>" "$(rlast GET /act/docs:rec/history h:authorization)"
fmode hist-evil
cli history docs:rec
rc_is "history of a hostile document" 0
has_ctl "$ALL" && bad "history: control bytes in the output" || ok "history: a hostile deployer name is sanitized"
all_has "GUARD: the hostile row was printed" "c0de1111"
ptycli "" history docs:rec
has_ctl "$ALL" && bad "history on a terminal: control bytes" || ok "history on a terminal: sanitized"
fmode rec

say "T8 rollback against the recording server (If-Match from the code tag, 412 on a race)"
rm -f "$CTRL.race" "$CTRL.codetag"; : > "$RLOG"
cli rollback docs:rec --to 2 --yes
rc_is "rollback --to 2 --yes" 0
eq "rollback: one POST .../rollback" 1 "$(rcount POST /act/docs:rec/rollback)"
jeq "$(rlast POST /act/docs:rec/rollback body)" "{\"sha256\":\"$E2H\"}" && ok "rollback by index: the body is the entry's hash triple and nothing else" || bad "rollback body: $(rlast POST /act/docs:rec/rollback body)"
eq "rollback: If-Match is the current code tag" '"code-1"' "$(rlast POST /act/docs:rec/rollback h:if-match)"
case "$(rlast POST /act/docs:rec/rollback h:content-type)" in application/json*) ok "rollback: Content-Type is JSON" ;; *) bad "rollback Content-Type: $(rlast POST /act/docs:rec/rollback h:content-type)" ;; esac
eq "rollback sends the stored token" "Bearer $TOK_FX" "$(rlast POST /act/docs:rec/rollback h:authorization)"
: > "$RLOG"
cli rollback docs:rec --to c0de11 --yes
rc_is "rollback --to HASHPREFIX of a source version" 0
jeq "$(rlast POST /act/docs:rec/rollback body)" "{\"sha256\":\"$E1R\",\"sourceSha256\":\"$E1S\",\"sourceMediaType\":\"text/javascript\"}" && ok "rollback by prefix: the full triple of a source version" || bad "rollback body: $(rlast POST /act/docs:rec/rollback body)"
: > "$RLOG"
cli rollback docs:rec --to 1 --yes
jeq "$(rlast POST /act/docs:rec/rollback body)" "{\"sha256\":\"$E1R\",\"sourceSha256\":\"$E1S\",\"sourceMediaType\":\"text/javascript\"}" && ok "rollback --to 1 is the newest superseded version" || bad "rollback --to 1 body: $(rlast POST /act/docs:rec/rollback body)"
cli rollback docs:rec --to AAAA22 --yes
jeq "$(rlast POST /act/docs:rec/rollback body)" "{\"sha256\":\"$E2H\"}" && ok "a hash prefix is matched without regard to case" || bad "uppercase prefix body: $(rlast POST /act/docs:rec/rollback body)"
# Targets that name no single older version are refused locally; nothing is sent.
for t in aaaa zzzz 0 4 999 cafe00 ba5e0000 "" ; do
  : > "$RLOG"
  cli rollback docs:rec --to "$t" --yes
  own_usage "rollback --to '$t' is refused (ambiguous, unknown, out of range or the current version)"
  eq "rollback --to '$t': no POST was sent" 0 "$(rcount POST /act/docs:rec/rollback)"
done
cli rollback docs:rec --yes
own_usage "rollback without --to"
# A concurrent --update between the read and the send: 412, exit 1, with a hint.
rm -f "$CTRL.codetag"; touch "$CTRL.race"; : > "$RLOG"
cli rollback docs:rec --to 2 --yes
rc_is "rollback that loses a race (412) is exit 1" 1
all_has "...the hint says the verb changed since it was read" "changed since"
eq "...the tag sent was the one read, not a re-read" '"code-1"' "$(rlast POST /act/docs:rec/rollback h:if-match)"
eq "...exactly one POST (no silent retry with the new tag)" 1 "$(rcount POST /act/docs:rec/rollback)"
cli --json rollback docs:rec --to 2 --yes
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read())["error"]; assert d["exit"] == 1 and d["status"] == 412'; then ok "rollback --json on 412: one error envelope with status 412"; else bad "rollback --json 412: $(printf '%s' "$OUT" | head -c 200)"; fi
rm -f "$CTRL.race"
cli rollback docs:rec --to 2 --yes
rc_is "after the race the next rollback re-reads the tag and succeeds" 0
cli --json rollback docs:rec --to 2 --yes
if [ "$RC" = 0 ] && printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert "error" not in d'; then ok "rollback --json on success: one JSON document, no error"; else bad "rollback --json: $(printf '%s' "$OUT" | head -c 200)"; fi
# Confirmation works like rm.
: > "$RLOG"
cli rollback docs:rec --to 2
own_usage "rollback without --yes and without a terminal"
err_has "...says to pass --yes" "--yes"
eq "...no POST was sent" 0 "$(rcount POST /act/docs:rec/rollback)"
ptycli $'n\n' rollback docs:rec --to 2
rc_is "rollback on a terminal: n is exit 2" 2
eq "...no POST was sent" 0 "$(rcount POST /act/docs:rec/rollback)"
ptymix pipe pty pty $'y\n' rollback docs:rec --to 2
rc_is "a piped y with stdout and stderr on a terminal is not consent (exit 2)" 2
eq "...no POST was sent" 0 "$(rcount POST /act/docs:rec/rollback)"
ptycli $'y\n' rollback docs:rec --to 2
rc_is "rollback on a terminal: y proceeds" 0
eq "...one POST was sent" 1 "$(rcount POST /act/docs:rec/rollback)"

say "T8 admin against the recording server"
: > "$RLOG"
cli admin reset
own_usage "admin reset without --yes (no terminal)"
ptycli $'y\n' admin reset
rc_is "admin reset on a terminal: answering y is not enough, --yes is required (exit 2)" 2
ptycli $'y\n' admin reset
all_has "...and it says so" "--yes"
eq "admin reset without --yes sent nothing" 0 "$(rcount POST /admin/reset)"
cli admin reset --yes
rc_is "admin reset --yes" 0
eq "admin reset --yes: one POST /admin/reset" 1 "$(rcount POST /admin/reset)"
eq "admin reset sends the stored token" "Bearer $TOK_FX" "$(rlast POST /admin/reset h:authorization)"
out_has "admin reset prints the server's answer" reset
cli --url "http://127.0.0.1:$P1" admin reset --yes
eq "admin reset to an ad-hoc target: sent without the stored token" "<none>" "$(rlast POST /admin/reset h:authorization)"
: > "$RLOG"
cli admin checkpoint
rc_is "admin checkpoint (no confirmation)" 0
eq "admin checkpoint: one POST" 1 "$(rcount POST /admin/checkpoint)"
out_has "admin checkpoint names the snapshot" checkpoint-1700-1
cli --json admin checkpoint
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert "checkpoint-1700-1" in json.dumps(d)'; then ok "admin checkpoint --json"; else bad "admin checkpoint --json: $(printf '%s' "$OUT" | head -c 200)"; fi
: > "$RLOG"
cli admin reown --from bob --to carol --path ws/acme --subtree --dry-run
rc_is "admin reown --dry-run" 0
jeq "$(rlast POST /admin/reown body)" '{"from":"bob","to":"carol","path":"ws/acme","subtree":true,"dryRun":true}' && ok "admin reown: the body carries from, to, path, subtree and dryRun" || bad "reown body: $(rlast POST /admin/reown body)"
out_has "admin reown prints the plan's verb" "ws/acme/{id}:onCreate"
out_has "...and the object count" 12
cli --json admin reown --from bob --to carol --path ws/acme --dry-run
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["objects"] == 12 and d["dryRun"] is True'; then ok "admin reown --json is the server's plan"; else bad "admin reown --json: $(printf '%s' "$OUT" | head -c 200)"; fi
if rlast POST /admin/reown body | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d.get("subtree", False) is False and d["dryRun"] is True'; then ok "without --subtree the body does not ask for one"; else bad "reown body: $(rlast POST /admin/reown body)"; fi
# Without --dry-run the move is real: it confirms like rm.
: > "$RLOG"
cli admin reown --from bob --to carol --path ws/acme --subtree
own_usage "admin reown without --dry-run and without --yes (no terminal)"
err_has "...says to pass --yes" "--yes"
eq "...nothing was sent" 0 "$(rcount POST /admin/reown)"
ptycli $'n\n' admin reown --from bob --to carol --path ws/acme --subtree
rc_is "admin reown on a terminal: n is exit 2" 2
eq "...nothing was sent" 0 "$(rcount POST /admin/reown)"
ptymix pipe pty pty $'y\n' admin reown --from bob --to carol --path ws/acme
rc_is "a piped y with stdout and stderr on a terminal is not consent (exit 2)" 2
eq "...nothing was sent" 0 "$(rcount POST /admin/reown)"
cli admin reown --from bob --to carol --path ws/acme --subtree --yes
rc_is "admin reown --yes" 0
eq "...one POST /admin/reown" 1 "$(rcount POST /admin/reown)"
if rlast POST /admin/reown body | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d.get("dryRun", False) is False and d["from"] == "bob" and d["to"] == "carol" and d["subtree"] is True'; then ok "...the body is not a dry run"; else bad "reown --yes body: $(rlast POST /admin/reown body)"; fi
ptycli $'y\n' admin reown --from bob --to carol --path ws/acme
rc_is "admin reown on a terminal: y proceeds" 0
eq "...a second POST was sent" 2 "$(rcount POST /admin/reown)"
cli admin reown --from bob --to carol --path ws/acme --dry-run
rc_is "GUARD: --dry-run needs no confirmation" 0
cli admin reown --to carol --path ws/acme --dry-run
own_usage "admin reown without --from"
cli admin reown --from bob --path ws/acme --dry-run
own_usage "admin reown without --to"

say "T8 events tail against scripted streams"
fdisc full; fmode sse-basic; : > "$RLOG"; : > "$FLOG"
CLI_TMO=40 cli --timeout 3 events tail docs/room
rc_is "events tail: the idle timeout ends it (exit 5)" 5
for w in one two three four; do eq "event '$w' printed exactly once (no loss, no repeat across the reconnect)" 1 "$(printf '%s\n' "$OUT" | grep -cw "$w")"; done
out_has "a gap event is printed" gap
out_has "...with its count" 5
eq "two connections: the first, then the reconnect" 2 "$(rcount GET /act/docs/room)"
case "$(rfirst GET /act/docs/room h:last-event-id)" in "<none>"|0) ok "the first request has no Last-Event-ID cursor" ;; *) bad "first Last-Event-ID: $(rfirst GET /act/docs/room h:last-event-id)" ;; esac
eq "the reconnect resumes with Last-Event-ID of the last event seen" 2 "$(rlast GET /act/docs/room h:last-event-id)"
eq "every request asks for an event stream" "text/event-stream text/event-stream" "$(rfirst GET /act/docs/room h:accept) $(rlast GET /act/docs/room h:accept)"
eq "...and carries the stored token on both connections" "Bearer $TOK_FX Bearer $TOK_FX" "$(rfirst GET /act/docs/room h:authorization) $(rlast GET /act/docs/room h:authorization)"
eq "...with no request body" 0 "$(rlast GET /act/docs/room len)"
: > "$RLOG"
CLI_TMO=40 cli --timeout 2 events tail docs/room --after 2
rc_is "events tail --after 2 (idle exit 5)" 5
eq "--after 2: the first request resumes at 2" 2 "$(rfirst GET /act/docs/room h:last-event-id)"
eq "--after 2: one connection" 1 "$(rcount GET /act/docs/room)"
out_has "--after 2: three is printed" three
out_has "--after 2: four is printed" four
eq "--after 2: one and two are not" 0 "$(printf '%s\n' "$OUT" | grep -cwE 'one|two')"
for bad_after in abc "" "1 2" $'1\r\nX-Evil: 1'; do
  : > "$RLOG"
  cli events tail docs/room --after "$bad_after"
  own_usage "events tail --after '$bad_after' is refused locally"
  eq "--after '$bad_after': no request was sent" 0 "$(rcount GET /act/docs/room)"
done
: > "$RLOG"
CLI_TMO=40 cli --url "http://127.0.0.1:$P1" --timeout 2 events tail docs/room
eq "events tail to an ad-hoc target: sent without the stored token" "<none>" "$(rfirst GET /act/docs/room h:authorization)"
# SIGINT is exit 130; --json is NDJSON.
: > "$RLOG"
sigtail_run "$SIG.a" '"event"' 5 40 --json events tail docs/room
eq "events tail --json: SIGINT is exit 130" 130 "$RC"
[ -z "$SIGNOHIT" ] && ok "events tail --json printed its events before the signal" || bad "events tail --json: the marker never came; stdout: $(printf '%s' "$OUT" | head -c 300)"
if printf '%s\n' "$OUT" | python3 -I -c '
import sys, json
ev = [json.loads(l) for l in sys.stdin.read().split("\n") if l]
got = [(str(e["id"]) if e.get("id") not in (None, "") else None, e["event"], e["data"]) for e in ev]
want = [("1", "ping", "one"), ("2", "ping", "two"), ("3", "ping", "three"), (None, "gap", "5"), ("4", "ping", "four")]
assert got == want, got'; then ok "events tail --json: one object per line with id, event and data, in order, each once"; else bad "events tail --json lines: $(printf '%s' "$OUT" | head -c 400)"; fi
sigtail_run "$SIG.b" four 1 40 events tail docs/room
eq "events tail (human): SIGINT is exit 130" 130 "$RC"
fmode sse-multi
sigtail_run "$SIG.c" line2 1 20 events tail docs/room
out_has "a multi-line data field: first line" line1
out_has "a multi-line data field: second line" line2
sigtail_run "$SIG.d" '"event"' 1 20 --json events tail docs/room
if printf '%s\n' "$OUT" | python3 -I -c 'import sys,json; e=json.loads(sys.stdin.read().split("\n")[0]); assert e["data"] == "line1\nline2" and e["event"] == "note" and str(e["id"]) == "7"'; then ok "--json joins data lines with a newline and keeps the event name and id"; else bad "multi --json: $(printf '%s' "$OUT" | head -c 300)"; fi
# The timeout is an idle timeout, not a total one: 8 events one second apart outlive --timeout 3.
fmode sse-drip
CLI_TMO=60 cli --timeout 3 events tail docs/room
rc_is "events keep a tail alive past --timeout while they flow; then idle ends it (exit 5)" 5
out_has "...every drip event arrived (the last one is drip-8)" drip-8

# Any received bytes reset the idle timer, comment lines included (the host sends a keep-alive comment every 15 s).
fmode sse-keepalive
sigtail_run "$SIG.k" after-keepalive 1 40 --timeout 3 events tail docs/room
eq "a stream that sends only comments for longer than --timeout stays up: SIGINT is exit 130, not an idle exit 5" 130 "$RC"
[ -z "$SIGNOHIT" ] && ok "...and the event after the comments was printed" || bad "keepalive: the event never came; stdout: $(printf '%s' "$OUT" | head -c 300)"

say "T8 events tail: size caps"
fmode sse-bigline; CLI_TMO=30 cli --max-bytes 100000 events tail docs/room
rc_is "an event line with no end over --max-bytes is exit 5" 5
[ "${#ALL}" -lt 5000 ] && ok "...none of it was printed" || bad "...${#ALL} chars were printed"
fmode sse-bigevent; CLI_TMO=30 cli --max-bytes 100000 events tail docs/room
rc_is "an event over --max-bytes (many data lines) is exit 5" 5
[ "${#ALL}" -lt 5000 ] && ok "...none of it was printed" || bad "...${#ALL} chars were printed"
fmode sse-manysmall
sigtail_run "$SIG.e" '"event":"m"' 200 40 --max-bytes 100000 --json events tail docs/room
eq "GUARD: 200 events totalling over --max-bytes are fine (the cap is per event): SIGINT is exit 130" 130 "$RC"
eq "...all 200 were printed" 200 "$(printf '%s\n' "$OUT" | grep -c '"event":"m"')"

say "T8 events tail: hostile server"
fmode sse-evil; : > "$RLOG"
ptycli "" --timeout 2 events tail docs/evil
rc_is "a hostile stream on a terminal ends at the idle timeout (exit 5)" 5
has_ctl "$ALL" && bad "events tail on a terminal: control bytes in the output" || ok "events tail on a terminal: names, ids and data are sanitized"
all_has "GUARD: the events were printed" ping
eq "an id holding a control byte is not the resume cursor: the reconnect sends the last good id" 1 "$(rlast GET /act/docs/evil h:last-event-id)"
eq "GUARD: the stream was reconnected (two requests)" 2 "$(rcount GET /act/docs/evil)"
ptycli "" --timeout 2 --json events tail docs/evil
has_ctl "$ALL" && bad "events tail --json on a terminal: control bytes" || ok "events tail --json on a terminal: C0 and C1 are escaped"
all_has "GUARD: the --json events were printed on the terminal" ping
: > "$RLOG"
CLI_TMO=30 cli --timeout 2 --json events tail docs/evil
if printf '%s' "$OUT" | python3 -I -c '
import sys, json
b = sys.stdin.buffer.read()
assert not [c for c in b if (c < 32 and c != 10) or c == 127], "raw control byte"
for l in b.decode("utf-8").split("\n"):
    if l: json.loads(l)'; then ok "events tail --json: no raw control byte, every line is JSON"; else bad "events tail --json bytes: $(printf '%s' "$OUT" | head -c 300)"; fi
has_ctl "$ERR" && bad "events tail: control bytes on stderr" || ok "events tail: stderr is clean"
for hm in redir json text textframes; do
  fmode "sse-$hm"; : > "$FLOG"; : > "$RLOG"
  CLI_TMO=30 cli events tail docs/room
  case "$hm" in
    redir) rc_is "[sse-$hm] a 3xx is exit 1" 1; all_has "[sse-$hm] the Location is reported" /landing
           eq "[sse-$hm] the redirect target got no request, so no token" 0 "$(hits $P2)" ;;
    *) rc_is "[sse-$hm] an answer that is not text/event-stream is refused (exit 1)" 1 ;;
  esac
  [ "$(hits $P1)" -ge 1 ] && ok "[sse-$hm] the stream request reached the fixture (the intercept fired)" || bad "[sse-$hm] no stream request"
  all_hasnt "[sse-$hm] the body was not printed" framesleak
  all_hasnt "[sse-$hm] ...nor its text" "hello"
  has_ctl "$ALL" && bad "[sse-$hm] control bytes in the output" || ok "[sse-$hm] the output is clean"
done
fmode sse-redir-reconnect; : > "$FLOG"; : > "$RLOG"
CLI_TMO=30 cli events tail docs/room
rc_is "a redirect on a reconnect is exit 1" 1
out_has "...the events before it were printed" first
all_has "...and the Location is reported" /landing
eq "...the redirect target got nothing, so no token on the reconnect" 0 "$(hits $P2)"
eq "GUARD: the reconnect reached the fixture (two stream requests)" 2 "$(rcount GET /act/docs/room)"
eq "...the reconnect carried the token to its own origin only" "Bearer $TOK_FX" "$(rlast GET /act/docs/room h:authorization)"
CLI_TMO=30 cli --json events tail docs/room
if printf '%s\n' "$OUT" | python3 -I -c '
import sys, json
ls = [json.loads(l) for l in sys.stdin.read().split("\n") if l]
assert ls[0]["event"] == "ping" and ls[0]["data"] == "first"
assert ls[-1]["error"]["exit"] == 1 and len(ls) == 2, ls'; then ok "events tail --json: the events, then one error envelope as the last line"; else bad "events tail --json on a reconnect redirect: $(printf '%s' "$OUT" | head -c 300)"; fi
fmode h-s401; CLI_TMO=30 cli events tail docs/room; rc_is "[events tail] 401 is exit 4" 4
fmode h-s403; CLI_TMO=30 cli events tail docs/room; rc_is "[events tail] 403 is exit 4" 4
fmode h-s500; CLI_TMO=30 cli events tail docs/room; rc_is "[events tail] 500 is exit 1" 1
fmode h-s500; CLI_TMO=30 cli --json events tail docs/room
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read())["error"]; assert d["exit"] == 1 and d["status"] == 500'; then ok "[events tail] --json: one error envelope with exit 1 and status 500"; else bad "[events tail] --json envelope: $(printf '%s' "$OUT" | head -c 200)"; fi
fmode h-problem-ansi; CLI_TMO=30 cli events tail docs/room
has_ctl "$ALL" && bad "[events tail] control bytes in a problem" || ok "[events tail] the problem text is sanitized"
all_has "GUARD (M4): [events tail] the problem detail was printed" "red"
fmode ok; fdisc full

# ---- 3e. T8 review round 1 (restact#486) --------------------------------------------------------
say "T8 round 1 (I1): admin success paths sanitize every server string, off a terminal and on one"
# A bidi override or isolate reaches a terminal as invisible reordering; has_ctl does not look for it.
has_bidi() { printf '%s' "$1" | LC_ALL=C python3 -I -c '
import sys
t = sys.stdin.buffer.read().decode("utf-8", "replace")
bad = [c for c in t if c in "\u061c\u200e\u200f" or "\u202a" <= c <= "\u202e" or "\u2066" <= c <= "\u2069"]
sys.exit(0 if bad else 1)'; }
clean_of() { # clean_of LABEL: no control, C1, DEL, ESC or bidi character in $ALL
  if has_ctl "$ALL" || has_bidi "$ALL"; then bad "$1: control or bidi characters reached the output: $(printf '%s' "$ALL" | head -c 200 | cat -v)"; else ok "$1"; fi
}
fmode rec; fdisc full; touch "$CTRL.eviladmin"; : > "$RLOG"
cli admin reown --from bob --to carol --path ws/acme --dry-run
rc_is "admin reown --dry-run against a hostile plan" 0
all_has "GUARD (I1): the plan was printed (the intercept fired)" PWNED
all_has "GUARD (I1): ...with its verb route" EVILroute
clean_of "I1: reown plan, off a terminal"
cli admin reown --from bob --to carol --path ws/acme --yes
rc_is "admin reown --yes against a hostile plan" 0
clean_of "I1: reown (real), off a terminal"
ptycli "" admin reown --from bob --to carol --path ws/acme --dry-run
rc_is "admin reown --dry-run on a terminal against a hostile plan" 0
all_has "GUARD (I1): the plan was printed on the terminal" PWNED
clean_of "I1: reown plan, on a terminal"
ptycli "" --json admin reown --from bob --to carol --path ws/acme --dry-run
all_has "GUARD (I1): the --json plan was printed on the terminal" PWNED
clean_of "I1: reown --json, on a terminal"
cli admin checkpoint
rc_is "admin checkpoint against a hostile answer" 0
all_has "GUARD (I1): the snapshot name was printed" CKPT
clean_of "I1: checkpoint, off a terminal"
ptycli "" admin checkpoint
all_has "GUARD (I1): the snapshot name was printed on the terminal" CKPT
clean_of "I1: checkpoint, on a terminal"
ptycli "" --json admin checkpoint
all_has "GUARD (I1): the --json answer was printed on the terminal" CKPT
clean_of "I1: checkpoint --json, on a terminal"
[ "$(rcount POST /admin/checkpoint)" -ge 3 ] && ok "GUARD (I1): the hostile checkpoint requests reached the fixture" || bad "GUARD (I1): checkpoint requests: $(rcount POST /admin/checkpoint)"
rm -f "$CTRL.eviladmin"

say "T8 round 1 (M1): rollback reads the code tag first, then the history, then sends"
: > "$RLOG"; rm -f "$CTRL.race" "$CTRL.codetag"
cli rollback docs:rec --to 2 --yes
rc_is "rollback for the request-order check" 0
order="$(python3 -I -c '
import sys, json
seq = []
for line in open(sys.argv[1]):
    r = json.loads(line)
    p = r["path"].replace("%3A", ":").replace("%3a", ":")
    if p.endswith("/code") and r["method"] == "GET": seq.append("code")
    elif p.endswith("/history") and r["method"] == "GET": seq.append("history")
    elif p.endswith("/rollback") and r["method"] == "POST": seq.append("rollback")
print(",".join(seq))' "$RLOG")"
eq "M1: the requests go code, history, rollback (a change after the tag read is then a 412)" "code,history,rollback" "$order"

say "T8 round 1 (M2): a stream of comments and empty lines is not a healthy connection"
fmode sse-storm; : > "$RLOG"
start=$(mono_s); start_ms=$(mono_ms)
CLI_TMO=25 cli events tail docs/room
took_ms=$(( $(mono_ms) - start_ms ))
rc_is "M2: retry 0 plus a comment, closed again and again, ends in exit 5" 5
[ $(($(mono_s) - start)) -le 20 ] && ok "M2: ...within seconds ($(($(mono_s) - start)) s)" || bad "M2: took $(($(mono_s) - start)) s"
[ "$took_ms" -ge 1500 ] && ok "M2: ...with a growing delay between connects ($took_ms ms)" || bad "M2: retry 0 gave no backoff ($took_ms ms, wanted at least 1500)"
n="$(rcount GET /act/docs/room)"
[ "$n" -ge 2 ] && [ "$n" -le 12 ] && ok "M2: a bounded number of connects ($n)" || bad "M2: $n connects (wanted 2 to 12)"

say "T8 round 2: a stream of bare id lines is not a healthy connection"
fmode sse-idstorm; : > "$RLOG"
start=$(mono_s)
CLI_TMO=25 cli events tail docs/room
rc_is "R2: retry 0 plus an id-only frame, closed again and again, ends in exit 5" 5
took=$(( $(mono_s) - start ))
[ "$took" -le 20 ] && ok "R2: ...within seconds ($took s)" || bad "R2: took $took s"
n="$(rcount GET /act/docs/room)"
[ "$n" -ge 2 ] && [ "$n" -le 12 ] && ok "R2: a bounded number of connects ($n)" || bad "R2: $n connects (wanted 2 to 12)"
fmode ok

say "T8 round 1 (M3): long history fields are truncated, a malformed hash still fails"
fmode rec; : > "$RLOG"; printf long > "$CTRL.hist"
cli history docs:rec
rc_is "M3: a history with a 300-character deployedBy lists" 0
all_has "GUARD (M3): the rows were printed" c0de1111
all_has "M3: the long cell is cut with an ellipsis" "…"
all_hasnt "M3: ...not printed whole" "$(rpt x 300)"
cli rollback docs:rec --to 1 --yes
rc_is "M3: a rollback by row works against that history" 0
printf badhash > "$CTRL.hist"
cli history docs:rec
rc_is "M3: a malformed hash still fails the parse" 5
rm -f "$CTRL.hist"

say "T8 round 1 (M5): a missing code ETag is exit 3 and names the feature"
touch "$CTRL.noetag"; : > "$RLOG"
cli rollback docs:rec --to 2 --yes
rc_is "M5: no ETag on the code is exit 3" 3
eq "M5: ...nothing was rolled back" 0 "$(rcount POST /act/docs:rec/rollback)"
err_has "M5: ...the message names verb-conditional-requests" verb-conditional-requests
err_has "M5: ...and the race check" "race"
rm -f "$CTRL.noetag"

say "T8 round 1 (M6, M7, M8, M9)"
: > "$RLOG"
cli events tail docs:summarize
own_usage "M6: events tail on a path with a colon"
err_has "M6: ...the hint says topics are object paths" "object path"
eq "M6: ...nothing was sent, not even discovery" 0 "$(rcount '' '')"
cli --help
case "$(printf '%s\n' "$OUT" | grep -- '--timeout')" in *idle*"events tail"*|*"events tail"*idle*) ok "M7: --timeout's help names the idle timeout of events tail" ;; *) bad "M7: --timeout help is: $(printf '%s\n' "$OUT" | grep -- '--timeout')" ;; esac
for t in zzzz a abc "" "12g"; do
  : > "$RLOG"
  cli rollback docs:rec --to "$t" --yes
  own_usage "M8: rollback --to '$t' is a bad form"
  eq "M8: --to '$t' sent nothing at all, not even discovery" 0 "$(rcount '' '')"
done
printf dup > "$CTRL.hist"; : > "$RLOG"
cli rollback docs:rec --to aaaa22 --yes
own_usage "M9: a hash shared by two entries is ambiguous"
err_has "M9: ...the hint points to the row number" "row"
eq "M9: ...nothing was rolled back" 0 "$(rcount POST /act/docs:rec/rollback)"
cli rollback docs:rec --to 2 --yes
rc_is "GUARD (M9): the row number still resolves one of the two" 0
rm -f "$CTRL.hist"; fmode ok; fdisc full


# ---- 3f. HTTP-shaped verbs in the CLI: deploy flags, Location, --header, whose error it is -------
# The `http` discovery variant advertises verb-http-handler, the host's header ceiling and two verbs
# with an httpVerb (hooks:recv, an action; hooks:feed, a function). $CTRL.resp scripts the verb's answer.
fresp() { printf '%s\t%s\t%s\t%s' "$1" "$2" "$3" "$4" > "$CTRL.resp"; }
fresp_clear() { rm -f "$CTRL.resp"; }
# The verb's own error opens with the host's sentence; anything else keeps "HTTP NNN".
own_error() { # own_error LABEL STATUS
  rc_is "$1: exit 1" 1
  err_has "$1: the verb answered $2" "the verb answered $2"
}
not_own_error() { # not_own_error LABEL STATUS [EXIT]; a 401 is the host's authentication exit, 4
  rc_is "$1: exit ${3:-1}" "${3:-1}"
  err_has "$1: HTTP $2" "HTTP $2"
  all_hasnt "$1: not presented as the verb's own error" "the verb answered"
}

say "HTTP verbs: each deploy flag is refused locally, naming the feature, when discovery lacks its token"
fmode rec; fdisc full; fresp_clear; : > "$FLOG"; : > "$RLOG"
n0="$(rcount POST /act/modules)"
cli deploy "$T7/v.js" --verb docs:hv --kind action --http
rc_is "--http without the token is exit 3" 3
err_has "--http: the refusal names the feature" verb-http-handler
cli deploy "$T7/v.js" --verb docs:hv --kind action --http --request-header x-event-type
rc_is "--request-header without the token is exit 3" 3
err_has "--request-header: the refusal names the feature" verb-http-handler
cli deploy "$T7/v.js" --verb docs:hv --kind action --http --http-produces text/csv
rc_is "--http-produces without the token is exit 3" 3
err_has "--http-produces: the refusal names the feature" verb-http-handler
cli deploy "$T7/v.js" --verb docs:hv --kind action --http --redirects same-origin
rc_is "--redirects without the token is exit 3" 3
err_has "--redirects: the refusal names the feature" verb-http-handler
cli deploy "$T7/v.js" --verb docs:hv --kind action --request-header x-event-type
rc_is "--request-header alone, without the token, is exit 3" 3
err_has "--request-header alone: the refusal names the feature" verb-http-handler
unsent "none of the refused deploys sent a module" POST /act/modules "$n0"
[ "$(rcount GET /.well-known/restact)" -ge 1 ] && ok "the gate read a discovery document without the token (the refusal came from it)" || bad "discovery was never read"
cli --json deploy "$T7/v.js" --verb docs:hv --kind action --http
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read())["error"]; assert d["exit"] == 3 and "verb-http-handler" in d["message"]'; then ok "--json: the refusal is an envelope with exit 3 naming the feature"; else bad "--json refusal: $(printf '%s' "$OUT" | head -c 200)"; fi

say "HTTP verbs: --request-query needs verb-http-query, and only that flag"
fdisc httpnoq; : > "$RLOG"
cli deploy "$T7/v.js" --verb docs:hq --kind action --http --request-query a
rc_is "--request-query without verb-http-query is exit 3" 3
err_has "--request-query: the refusal names the feature" verb-http-query
eq "the refused deploy sent no module" 0 "$(rcount POST /act/modules)"
cli deploy "$T7/v.js" --verb docs:hq --kind action --http
rc_is "--http alone still deploys on a host without verb-http-query" 0
fdisc full

say "HTTP verbs: --runs-as caller needs no token"
cli deploy "$T7/v.js" --verb docs:rc --kind action --runs-as caller
rc_is "deploy --runs-as caller" 0
eq "--runs-as caller is sent as runs_as=caller" caller "$(rlast POST /act/modules q:runs_as)"
cli deploy "$T7/v.js" --verb docs:ro --kind action --runs-as owner
eq "--runs-as owner still sends runs_as=owner" owner "$(rlast POST /act/modules q:runs_as)"
cli deploy "$T7/v.js" --verb docs:rb --kind action --runs-as bogus
own_usage "--runs-as bogus is refused locally"
cli deploy "$T7/v.js" --verb docs:rb --update --runs-as caller
own_usage "--update with --runs-as caller is refused (an update replaces only the code)"

say "HTTP verbs: the deploy flags map to the wire"
fdisc http
cli deploy "$T7/v.js" --verb hooks:recv --kind action --http
rc_is "deploy --http" 0
eq "--http is http=true" true "$(rlast POST /act/modules q:http)"
eq "--http alone declares no request headers" "<none>" "$(rlast POST /act/modules q:request_headers)"
eq "--http alone declares no produces" "<none>" "$(rlast POST /act/modules q:http_produces)"
eq "--http alone declares no redirects" "<none>" "$(rlast POST /act/modules q:redirects)"
cli deploy "$T7/v.js" --verb hooks:recv --kind action --http --request-header x-event-type --request-header x-delivery-id \
  --http-produces text/csv --http-produces application/xml --redirects same-origin
rc_is "deploy with every HTTP flag" 0
eq "--request-header (repeated) is one comma list" x-event-type,x-delivery-id "$(rlast POST /act/modules q:request_headers)"
eq "--http-produces (repeated) is one comma list" text/csv,application/xml "$(rlast POST /act/modules q:http_produces)"
eq "--redirects" same-origin "$(rlast POST /act/modules q:redirects)"
eq "http=true rides along" true "$(rlast POST /act/modules q:http)"
cli deploy "$T7/v.js" --verb hooks:recv --kind action --http --request-query a --request-query b
rc_is "deploy --http with --request-query" 0
eq "--request-query (repeated) is one comma list" a,b "$(rlast POST /act/modules q:request_query)"
cli deploy "$T7/v.js" --verb hooks:recv --kind action --http --request-query a --request-query '*'
eq "--request-query takes a '*'" 'a,*' "$(rlast POST /act/modules q:request_query)"
cli deploy "$T7/v.js" --verb hooks:recv --kind action --http
eq "--http alone declares no request query" "<none>" "$(rlast POST /act/modules q:request_query)"
cli deploy "$T7/v.js" --verb hooks:recv --kind action --http --redirects none
eq "--redirects none" none "$(rlast POST /act/modules q:redirects)"
n0="$(rcount POST /act/modules)"
cli deploy "$T7/v.js" --verb hooks:recv --kind action --http --redirects bogus;                own_usage "--redirects bogus is refused locally"
cli deploy "$T7/v.js" --verb hooks:recv --kind action --http --request-header 'not a name';    own_usage "--request-header with a space is refused locally"
cli deploy "$T7/v.js" --verb hooks:recv --kind action --http --request-header $'x-a\r\nx-b: 1'; own_usage "--request-header with a line break is refused locally"
cli deploy "$T7/v.js" --verb hooks:recv --kind action --http --http-produces 'text/csv,text/html'; own_usage "--http-produces takes one media type per flag"
cli deploy "$T7/v.js" --verb hooks:recv --kind action --http --request-header 'x-*';            own_usage "--request-header with a '*' is refused locally, as the host does"
cli deploy "$T7/v.js" --verb hooks:recv --update --http;                         own_usage "--update with --http is refused (an update replaces only the code)"
cli deploy "$T7/v.js" --verb hooks:recv --kind action --request-query a;                       own_usage "--request-query without --http is refused locally"
err_has "--request-query without --http: the refusal says to add --http" "add --http"
unsent "none of the refused deploys sent a module" POST /act/modules "$n0"

say "HTTP verbs: a human-mode deploy prints the host's warnings to stderr"
touch "$CTRL.deploywarn"
cli deploy "$T7/v.js" --verb docs:warn --kind action
rc_is "deploy answered with warnings" 0
err_has "the first warning is on stderr" WARNMARK1
err_has "the second warning is on stderr" WARNMARK2
case "$OUT" in *WARNMARK*) bad "a warning reached stdout: $OUT" ;; *) ok "no warning on stdout" ;; esac
clean_of "the warnings are sanitized (no control, C1 or bidi characters)"
rm -f "$CTRL.deploywarn"
cli deploy "$T7/v.js" --verb docs:nowarn --kind action
rc_is "deploy with no warnings" 0
case "$ERR" in *WARNMARK*|*"warning"*) bad "stderr had a warning on a clean deploy: $ERR" ;; *) ok "a clean deploy prints no warning" ;; esac

say "HTTP verbs: call prints a Location and exits 0 on a 201, 302 or 303 (never follows it)"
fdisc http; : > "$FLOG"; : > "$RLOG"
fresp 201 text/plain /act/things/7 ""
cli call hooks:recv --input x
rc_is "a 201 with a Location" 0
err_has "the Location is on stderr" /act/things/7
case "$OUT" in *"/act/things/7"*) bad "the Location was printed on stdout: $OUT" ;; *) ok "the Location is not on stdout" ;; esac
fresp 303 text/plain /act/jobs/9 ""
cli call hooks:recv --input x
rc_is "a 303 (an action's redirect) with a Location" 0
err_has "the 303 Location is on stderr" /act/jobs/9
fresp 302 text/plain /act/feed/2 ""
cli call hooks:feed
rc_is "a 302 (a function's redirect) with a Location" 0
err_has "the 302 Location is on stderr" /act/feed/2
cli --json call hooks:feed
rc_is "--json on a 302 with a Location" 0
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["location"] == "/act/feed/2" and d["status"] == 302, d'; then ok "--json carries status and location"; else bad "--json redirect: $(printf '%s' "$OUT" | head -c 300)"; fi
fresp 201 text/plain "" ""
cli --json call hooks:recv --input x
rc_is "--json on a 201 without a Location" 0
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["status"] == 201 and not d.get("location"), d'; then ok "--json: no location member when the host sent none"; else bad "--json 201: $(printf '%s' "$OUT" | head -c 300)"; fi
cli call hooks:recv --input x
rc_is "a 201 without a Location" 0
case "$ERR" in *ocation*) bad "stderr named a Location the host never sent: $ERR" ;; *) ok "...and prints no Location line" ;; esac
fresp 302 text/plain "" ""
cli call hooks:feed
rc_is "a 302 without a Location is not a success" 1
n2="$(hits "$P2")"
fresp 303 text/plain "http://127.0.0.1:$P2/landing" ""
cli call hooks:recv --input x
rc_is "a 303 to another origin" 0
err_has "the cross-origin Location is printed" "http://127.0.0.1:$P2/landing"
eq "...and not followed (the landing server got nothing)" "$n2" "$(hits "$P2")"
# hyper refuses a response with a raw C0 byte in a header, so that fixture only has to fail cleanly.
fresp 303 text/plain $'/x\x1b[31mred\x07\x7f/end' ""
cli call hooks:recv --input x
[ "$RC" -ne 0 ] && ok "a Location holding raw C0 bytes is not a success (exit $RC)" || bad "a Location holding raw C0 bytes exited 0"
case "$OUT$ERR" in *$'\x1b'*|*$'\x07'*|*$'\x7f'*) bad "raw C0 bytes reached stdout or stderr" ;; *) ok "no raw 0x1b, 0x07 or 0x7f on stdout or stderr" ;; esac
# Bytes hyper passes through: U+009B (CSI) and U+202E (a bidi override) must not reach the terminal raw.
loc_clean() { # loc_clean LABEL
  has_ctl "$OUT$ERR" && bad "$1: a control character reached the output raw" || ok "$1: no raw control character"
  case "$OUT$ERR" in *$'\xe2\x80\xae'*) bad "$1: a raw U+202E reached the output" ;; *) ok "$1: no raw U+202E" ;; esac
}
fresp 303 text/plain $'/x\xc2\x9b31m/a\xe2\x80\xaeb/end' ""
cli call hooks:recv --input x
rc_is "a Location holding U+009B and U+202E" 0
loc_clean "Location (human)"
cli --json call hooks:recv --input x
rc_is "--json on a Location holding U+009B and U+202E" 0
loc_clean "Location (--json)"
fresp_clear

say "HTTP verbs: call --header is checked against the declared list when discovery lists the verb"
: > "$RLOG"
cli call hooks:recv --input x --header x-event-type=push
rc_is "a declared header" 0
eq "...is sent as given" push "$(rlast POST /act/hooks:recv h:x-event-type)"
cli call hooks:recv --input x --header x-event-type=push --header x-delivery-id=d-1
eq "...a second declared header is sent too" d-1 "$(rlast POST /act/hooks:recv h:x-delivery-id)"
cli call hooks:recv --input x --header X-Event-Type=Push
eq "a declared name matches in any case" Push "$(rlast POST /act/hooks:recv h:x-event-type)"
cli call hooks:recv --input x --header 'x-event-type=a=b'
eq "a header value keeps its own '='" 'a=b' "$(rlast POST /act/hooks:recv h:x-event-type)"
n0="$(rcount POST /act/hooks:recv)"
cli call hooks:recv --input x --header x-other=1
own_usage "an undeclared header is refused locally"
err_has "...the refusal lists the declared names (x-event-type)" x-event-type
err_has "...the refusal lists the declared names (x-delivery-id)" x-delivery-id
cli call hooks:recv --input x --header x-event-type=push --header x-other=1
own_usage "one undeclared header refuses the whole call"
unsent "nothing was sent for the refused calls" POST /act/hooks:recv "$n0"
n2="$(rcount GET /act/hooks:feed)"
cli call hooks:feed --header x-event-type=push
own_usage "a verb that declares no header refuses any"
n1="$(rcount POST /act/jobs:run)"
cli call jobs:run --input x --header x-event-type=push
own_usage "a listed verb with no httpVerb refuses any header"
unsent "nothing was sent for the verb that declares none" GET /act/hooks:feed "$n2"
unsent "nothing was sent for the plain verb" POST /act/jobs:run "$n1"
cli call hooks:recv --input x --header 'authorization=Bearer evil'
own_usage "a credential header is never sent from --header"
cli call hooks:recv --input x --header $'x-event-type=a\r\nx-evil: 1'
own_usage "a header value with a line break is refused"
cli call hooks:recv --input x --header 'no-equals-sign'
own_usage "a --header without NAME=VALUE is refused"
unsent "none of those reached the verb" POST /act/hooks:recv "$n0"
eq "no request carried the injected header" "<none>" "$(rlast POST /act/hooks:recv h:x-evil)"

say "HTTP verbs: --header is sent as given for a verb the caller's discovery does not list"
cli call nosuch:thing --post --input x --header x-any=1
rc_is "--post to an unlisted verb with a header" 0
eq "...the header is sent as given" 1 "$(rlast POST /act/nosuch:thing h:x-any)"
eq "...once, with the stored token and no other credential" "Bearer $TOK_FX" "$(rlast POST /act/nosuch:thing h:authorization)"
n1="$(rcount POST /act/nosuch:thing)"
cli call nosuch:thing --post --input x --header 'authorization=Bearer evil'
own_usage "a credential header is never sent from --header, listed or not"
unsent "...nothing was sent" POST /act/nosuch:thing "$n1"
cli call nosuch:thing --header x-any=1
own_usage "an unlisted verb without --get or --post is still refused for its method"

say "HTTP verbs: --get/--post does not change the --header rule for a verb discovery lists"
n0="$(rcount POST /act/hooks:recv)"; n1="$(rcount GET /act/hooks:feed)"
cli call hooks:recv --post --input x --header x-other=1
own_usage "--post with an undeclared header on a listed verb is refused"
err_has "...the refusal lists the declared names" x-event-type
cli call hooks:feed --get --header x-event-type=push
own_usage "--get with an undeclared header on a listed verb is refused"
unsent "nothing was sent for either refused call (POST)" POST /act/hooks:recv "$n0"
unsent "nothing was sent for either refused call (GET)" GET /act/hooks:feed "$n1"
cli call hooks:recv --post --input x --header x-event-type=pushed
rc_is "--post with a declared header on a listed verb" 0
eq "...the declared header is sent" pushed "$(rlast POST /act/hooks:recv h:x-event-type)"

say "HTTP verbs: --get/--post gives the same answer with and without --header (a 3xx needs the verb's entry)"
fdisc http; : > "$RLOG"
fresp 303 text/plain /act/jobs/9 ""
cli call hooks:recv --post --input x
rc_is "--post: a 303 from an HTTP action" 0
err_has "--post: the Location is on stderr" /act/jobs/9
e1="$ERR"
cli call hooks:recv --post --input x --header x-event-type=a
rc_is "--post --header: the same 303" 0
eq "...with the same stderr" "$e1" "$ERR"
fresp 302 text/plain /act/feed/2 ""
cli call hooks:feed --get
rc_is "--get: a 302 from an HTTP function" 0
err_has "--get: the Location is on stderr" /act/feed/2
fresp 302 text/plain /act/x ""
cli call jobs:run --post --input x
rc_is "--post: a 302 from a plain verb is not a success" 1
cli call nosuch:thing --post --input x
rc_is "--post: a 302 from an unlisted verb is not a success" 1
fresp 409 text/plain "" "already queued"
cli call hooks:recv --post --input x
own_error "--post: the verb's own 409" 409
e1="$ERR"
cli call hooks:recv --post --input x --header x-event-type=a
own_error "--post --header: the verb's own 409" 409
eq "...with the same stderr" "$e1" "$ERR"
fresp 502 text/plain "" "bad gateway"
d0="$(rcount GET /.well-known/restact)"
cli call hooks:recv --post --input x
not_own_error "--post: a 502" 502
eq "a status no verb can answer reads no discovery document" "$d0" "$(rcount GET /.well-known/restact)"
fresp_clear

say "HTTP verbs: a 302 is for a function and a 303 for an action, and only where redirects are admitted"
fresp 302 text/plain /act/x ""
cli call hooks:recv --input x
rc_is "a 302 from an action is not a success" 1
fresp 303 text/plain /act/x ""
cli call hooks:feed
rc_is "a 303 from a function is not a success" 1
cli call hooks:quiet --input x
rc_is "a 303 from a verb with redirects none is not a success" 1
fresp 302 text/plain /act/x ""
cli call hooks:quiet --input x
rc_is "a 302 from a verb with redirects none is not a success" 1
fresp_clear

say "HTTP verbs: --json -o FILE carries the Location"
fresp 303 text/plain /act/jobs/9 ""
cli --json call hooks:recv --input x -o "$T7/loc.out"
rc_is "--json -o on a 303 with a Location" 0
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["location"] == "/act/jobs/9", d'; then ok "--json -o carries location"; else bad "--json -o: $(printf '%s' "$OUT" | head -c 300)"; fi
fresp_clear

say "HTTP verbs: each header field goes out once"
: > "$RLOG"
cli call hooks:form --input a=1 --header content-type=application/x-www-form-urlencoded
rc_is "--header content-type with an input" 0
eq "one Content-Type goes out" 1 "$(rlast POST /act/hooks:form hn:content-type)"
eq "...and it is the --header value" application/x-www-form-urlencoded "$(rlast POST /act/hooks:form h:content-type)"
cli call nosuch:thing --post --input a=1 --header content-type=application/x-www-form-urlencoded
eq "an unlisted verb: one Content-Type" 1 "$(rlast POST /act/nosuch:thing hn:content-type)"
eq "...the --header value" application/x-www-form-urlencoded "$(rlast POST /act/nosuch:thing h:content-type)"
cli call hooks:form --input a=1 --header accept=text/csv
eq "--header accept alone: one Accept" 1 "$(rlast POST /act/hooks:form hn:accept)"
eq "...the --header value" text/csv "$(rlast POST /act/hooks:form h:accept)"
n0="$(rcount POST /act/hooks:form)"
cli call hooks:form --input a=1 --accept text/plain --header accept=text/csv
own_usage "--header accept with --accept is refused"
err_has "...naming --accept" "--accept"
err_has "...and --header" "--header"
cli call hooks:form --input a=1 --idempotency-key k1 --header idempotency-key=k2
own_usage "--header idempotency-key with --idempotency-key is refused"
cli call nosuch:thing --post --input a=1 --accept text/plain --header Accept=text/csv
own_usage "the same refusal for an unlisted verb, in any letter case"
unsent "none of the conflicting calls was sent" POST /act/hooks:form "$n0"

say "HTTP verbs: --header refuses the framing names and a repeated name"
n0="$(rcount POST /act/hooks:form)"; n1="$(rcount POST /act/nosuch:thing)"
for fh in content-length transfer-encoding host connection te upgrade expect trailer; do
  cli call hooks:form --input a=1 --header "$fh=x"
  own_usage "--header $fh is refused"
  cli call nosuch:thing --post --input a=1 --header "$(printf '%s' "$fh" | tr a-z A-Z)=x"
  own_usage "--header $(printf '%s' "$fh" | tr a-z A-Z) is refused for an unlisted verb, in any letter case"
done
cli call hooks:form --input a=1 --header content-type=a/b --header Content-Type=c/d
own_usage "a repeated --header name is refused"
case "$ERR" in *[Cc]ontent-[Tt]ype*) ok "...the refusal names the field" ;; *) bad "the refusal does not name the field: $ERR" ;; esac
cli call nosuch:thing --post --input a=1 --header x-a=1 --header X-A=2
own_usage "a repeated --header name is refused for an unlisted verb too"
unsent "none of the framing or repeated-name calls was sent (hooks:form)" POST /act/hooks:form "$n0"
unsent "none of the framing or repeated-name calls was sent (nosuch:thing)" POST /act/nosuch:thing "$n1"

say "HTTP verbs: the verb's own error body is capped"
big="$(head -c 5000 /dev/zero | tr '\0' a)"
fresp 409 text/plain "" "$big"
cli call hooks:recv --input x
own_error "a 5000-byte verb error" 409
err_has "...says it was cut" "(truncated)"
[ "${#ERR}" -lt 1600 ] && ok "...and stderr holds at most about 1 KiB of it (${#ERR})" || bad "stderr holds ${#ERR} characters"
cli --json call hooks:recv --input x
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; m=json.loads(sys.stdin.read())["error"]["message"]; assert len(m) < 1600 and "(truncated)" in m, len(m)'; then ok "--json: the message is capped too"; else bad "--json message not capped"; fi
fresp_clear

say "HTTP verbs: whose error it is (three tests: httpVerb present, one of the kind's statuses, a type in produces)"
fdisc http; : > "$RLOG"
fresp 409 text/plain "" "already queued"
cli call hooks:recv --input x
own_error "a verb's own text/plain 409" 409
err_has "...its body is shown" "already queued"
fresp 409 "text/plain; charset=utf-8" "" "already queued"
cli call hooks:recv --input x
own_error "the same with a charset parameter" 409
fresp 409 "TEXT/Plain" "" "already queued"
cli call hooks:recv --input x
own_error "the same in another letter case" 409
fresp 400 text/plain "" "bad event"
cli call hooks:recv --input x
own_error "a verb's own 400 in a declared type" 400
fresp 400 application/json "" '{"error":"no"}'
cli call hooks:feed
own_error "a function's own JSON 400 in a declared type" 400
fresp 409 text/plain "" $'oops \x1b[31mred\x07 end'
cli call hooks:recv --input x
own_error "a verb's own error with control bytes" 409
clean_of "the verb's own error body is sanitized"
fresp 400 - "" ""
cli call hooks:recv --input x
not_own_error "a 400 with no content type, as hyper sends" 400
fresp 502 text/plain "" "bad gateway"
cli call hooks:recv --input x
not_own_error "a proxy's 502 in a declared type" 502
fresp 500 text/plain "" "boom"
cli call hooks:recv --input x
not_own_error "a 500 in a declared type" 500
for st in 401 412 429; do
  fresp "$st" text/plain "" "nope"
  cli call hooks:recv --input x
  not_own_error "a $st in a declared type (the host's, not one of the verb's statuses)" "$st" "$([ "$st" = 401 ] && echo 4 || echo 1)"
done
fresp 409 text/html "" "<p>conflict</p>"
cli call hooks:recv --input x
not_own_error "a 409 in a type the verb does not declare" 409
fresp 400 application/json "" '{"a":1}'
cli call hooks:recv --input x
not_own_error "a 400 JSON for a verb that declares only text/plain" 400
fresp 409 application/problem+json "" '{"type":"about:blank","title":"conflict","status":409,"detail":"HOSTMARK"}'
cli call hooks:recv --input x
rc_is "the host's own problem+json 409 (not a declared type): exit 1" 1
all_has "...it keeps the host's problem" HOSTMARK
all_hasnt "...and is not presented as the verb's own error" "the verb answered"
fresp 409 text/plain "" "plain verb"
cli call jobs:run --input x
not_own_error "a text/plain 409 from a verb with no httpVerb" 409
cli call nosuch:thing --post --input x
not_own_error "a text/plain 409 from a verb the caller's discovery does not list" 409
fdisc full
fresp 409 text/plain "" "no token"
cli call hooks:recv --post --input x
not_own_error "a text/plain 409 when discovery has no HTTP verbs at all" 409
fdisc http
fresp 409 text/plain "" "already queued"
cli --json call hooks:recv --input x
rc_is "--json on the verb's own error" 1
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read())["error"]; assert d["status"] == 409 and "the verb answered 409" in d["message"], d'; then ok "--json: the envelope carries status 409 and the verb's sentence"; else bad "--json own error: $(printf '%s' "$OUT" | head -c 300)"; fi
fresp 502 text/plain "" "bad gateway"
cli --json call hooks:recv --input x
if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read())["error"]; assert d["status"] == 502 and "the verb answered" not in d["message"], d'; then ok "--json: a proxy's 502 is not the verb's sentence"; else bad "--json proxy 502: $(printf '%s' "$OUT" | head -c 300)"; fi
fresp_clear; fdisc full

# ---- 4. discover against restactd, both backends ---------------------------------------------
start_host() { # start_host [extra env...]
  stop_host
  DATA="$TMP/data.$RANDOM"; mkdir -p "$DATA"
  env RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=strict RESTACT_DATA_DIR="$DATA" ${JS_RUNNER:+RESTACT_JS_RUNNER_WASM=$JS_RUNNER} ${PY_RUNNER:+RESTACT_PY_RUNNER_WASM=$PY_RUNNER} "$@" "$HOSTBIN" >"$HLOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "localhost:$P/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "restactd did not come up: $(tail -3 "$HLOG")"; return 1
}

# ---- 4b. T7 commands against restactd, both backends -----------------------------------------
# The runners and the example verb are found in this checkout, else in the main checkout (a worktree
# has no build output of its own). A missing artifact skips its legs; RESTACT_REQUIRE_JS=1 /
# RESTACT_REQUIRE_PY=1 / RESTACT_REQUIRE_DEMO=1 turn the skip into a failure, as the other suites do.
MAINROOT="$(cd "$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)/.." 2>/dev/null && pwd)"
find_art() { local r; for r in "$ROOT" "$MAINROOT"; do [ -n "$r" ] && [ -f "$r/$1" ] && { echo "$r/$1"; return; }; done; }
JS_RUNNER="$(find_art examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm)"
PY_RUNNER="$(find_art examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm)"
DEMO_WASM="$(find_art examples/demo/target/wasm32-wasip1/release/demo.wasm)"
need_art() { # need_art PATH LABEL REQUIRE_VAR
  [ -n "$1" ] && return 0
  if [ "${!3:-}" = 1 ]; then bad "$2 not built but $3=1"; else say "skip: $2 not built"; fi
  return 1
}
curl_auth() { local tok="$1"; shift; curl -gs -H "Authorization: Bearer $tok" "$@"; }
jeq() { # jeq A B: do two JSON texts hold the same value?
  python3 -I -c 'import sys,json; sys.exit(0 if json.loads(sys.argv[1]) == json.loads(sys.argv[2]) else 1)' "$1" "$2" 2>/dev/null
}

t7_real() {
  local L="$1" TOKA TOKB B="http://127.0.0.1:$P"
  TOKA="$(mint alice)"; TOKB="$(mint bob)"
  say "[$L] T7: put, get, ls objects, rm on restactd"
  cli put t7/doc1 "$T7/data.json"
  rc_is "[$L] put a JSON file" 0
  cli get t7/doc1
  rc_is "[$L] get it back" 0
  jeq "$OUT" "$(cat "$T7/data.json")" && ok "[$L] get returns the stored JSON" || bad "[$L] get returned: $(printf '%s' "$OUT" | head -c 200)"
  STDIN_DATA='{"a":1}' cli put t7/doc2 -; unset STDIN_DATA
  rc_is "[$L] put - from stdin" 0
  cli get t7/doc2
  jeq "$OUT" '{"a":1}' && ok "[$L] stdin body stored" || bad "[$L] doc2 was: $OUT"
  cli put t7/txt "$T7/note.txt" --content-type text/plain
  rc_is "[$L] put --content-type text/plain" 0
  case "$(curl_auth "$TOKA" -sI "$B/act/t7/txt")" in *[Tt]ext/plain*) ok "[$L] the stored content type is text/plain" ;; *) bad "[$L] content type lost" ;; esac
  cli put t7/bin "$T7/bin.dat"
  rc_is "[$L] put a binary file" 0
  case "$(curl_auth "$TOKA" -sI "$B/act/t7/bin")" in *application/octet-stream*) ok "[$L] binary defaults to application/octet-stream" ;; *) bad "[$L] binary content type" ;; esac
  cli get t7/bin -o "$T7/bin.out"
  rc_is "[$L] get -o FILE of binary" 0
  cmp -s "$T7/bin.dat" "$T7/bin.out" && ok "[$L] -o FILE holds the bytes unchanged" || bad "[$L] -o FILE differs"
  cli get t7/bin
  rc_is "[$L] get of binary with stdout redirected" 0
  cmp -s "$T7/bin.dat" "$TMP/stdout" && ok "[$L] stdout holds the bytes unchanged" || bad "[$L] stdout bytes differ"
  ptycli "" get t7/bin
  own_usage "[$L] get of binary on a terminal without -o is refused"
  all_has "[$L] ...and names -o" -o
  [ "${#OUT}" -lt 1000 ] && ok "[$L] ...no body reached the terminal" || bad "[$L] the terminal got ${#OUT} chars"
  ptycli "" get t7/bin -o "$T7/bin.tty.out"
  rc_is "[$L] get -o FILE of binary on a terminal" 0
  cmp -s "$T7/bin.dat" "$T7/bin.tty.out" && ok "[$L] ...the file holds the bytes" || bad "[$L] tty -o file differs"
  # --if-match: the object's ETag from the data plane.
  local et; et="$(curl_auth "$TOKA" -sI "$B/act/t7/doc1" | awk 'tolower($1)=="etag:"{print $2}' | tr -d '\r')"
  [ -n "$et" ] && ok "[$L] the object has an ETag ($et)" || bad "[$L] no ETag on t7/doc1"
  printf '{"title":"second"}' > "$T7/data2.json"
  cli put t7/doc1 "$T7/data2.json" --if-match '"stale-tag"'
  rc_is "[$L] put with a stale --if-match is exit 1 (412)" 1
  cli get t7/doc1
  jeq "$OUT" "$(cat "$T7/data.json")" && ok "[$L] ...and the object is unchanged" || bad "[$L] the stale put changed the object"
  cli put t7/doc1 "$T7/data2.json" --if-match "$et"
  rc_is "[$L] put with the current --if-match" 0
  cli get t7/doc1
  # PUT merges string-valued fields (docs/http-api.md), so kind survives.
  jeq "$OUT" '{"kind":"note","title":"second"}' && ok "[$L] ...and the object changed" || bad "[$L] doc1 after: $OUT"
  cli RESTACT_TOKEN=not-a-valid-token put t7/doc9 "$T7/data.json"
  rc_is "[$L] put with a bad token is exit 4" 4
  cli get t7/never-written
  rc_is "[$L] get of an absent object is exit 1" 1
  cli get 't7/../etc'
  own_usage "[$L] get of a dot-segment path is refused locally"

  say "[$L] T7: ls objects"
  cli put t7/ls/a "$T7/data.json"; cli put t7/ls/b "$T7/data2.json"; cli put other/c "$T7/data.json"
  cli ls objects --prefix t7/ls/
  rc_is "[$L] ls objects --prefix" 0
  out_has "[$L] the prefix lists t7/ls/a" t7/ls/a
  out_has "[$L] the prefix lists t7/ls/b" t7/ls/b
  case "$OUT" in *other/c*) bad "[$L] the prefix listed other/c" ;; *) ok "[$L] the prefix excludes other/c" ;; esac
  cli ls objects --prefix t7/ls/ --limit 1
  eq "[$L] --limit 1 lists one object" 1 "$(printf '%s\n' "$OUT" | grep -c 't7/ls/')"
  cli ls objects --prefix t7/ls/ --filter kind=note
  out_has "[$L] --filter keeps the matching object" t7/ls/a
  case "$OUT" in *t7/ls/b*) bad "[$L] --filter listed a non-matching object" ;; *) ok "[$L] --filter drops the others" ;; esac
  cli --json ls objects --prefix t7/ls/
  if printf '%s' "$OUT" | python3 -I -c 'import sys,json; t=json.dumps(json.loads(sys.stdin.read())); assert "t7/ls/a" in t and "t7/ls/b" in t'; then ok "[$L] ls objects --json"; else bad "[$L] ls objects --json: $(printf '%s' "$OUT" | head -c 200)"; fi

  say "[$L] T7: rm"
  cli put t7/rmme "$T7/data.json"
  cli rm t7/rmme
  own_usage "[$L] rm without --yes and without a terminal"
  cli get t7/rmme
  rc_is "[$L] ...the object is still there" 0
  ptycli $'n\n' rm t7/rmme
  fails_own "[$L] rm on a terminal: n does not delete"
  rc_is "[$L] I2: a declined prompt is exit 2" 2
  ptymix pipe pty pty $'y\n' rm t7/rmme
  rc_is "[$L] I2: a piped y with stdout and stderr on a terminal is not consent (exit 2)" 2
  cli get t7/rmme
  rc_is "[$L] ...still there" 0
  ptycli $'y\n' rm t7/rmme
  rc_is "[$L] rm on a terminal: y deletes" 0
  cli get t7/rmme
  rc_is "[$L] ...gone" 1
  cli rm t7/doc2 --yes
  rc_is "[$L] rm --yes" 0
  cli get t7/doc2
  rc_is "[$L] ...gone" 1
  cli RESTACT_TOKEN=not-a-valid-token rm t7/doc1 --yes
  rc_is "[$L] rm with a bad token is exit 4" 4
  cli get t7/doc1
  rc_is "[$L] ...the object survived" 0

  # ---- deploy and call ----
  say "[$L] T7: deploy and call"
  cli put t7js "$T7/open.json"; cli put t7w "$T7/data.json"; cli put t7w/42 "$T7/data.json"; cli put t7py "$T7/data.json"
  if need_art "$JS_RUNNER" "JavaScript runner" RESTACT_REQUIRE_JS; then
    printf 'function invoke(i){ return "js1:"+i; }\n' > "$T7/e1.js"
    printf 'function invoke(i){ return "js2:"+i; }\n' > "$T7/e2.js"
    printf 'function invoke(i){ return "fn:"+i; }\n' > "$T7/fn.js"
    printf 'function invoke(i){ return "who"; }\n' > "$T7/who.js"
    printf 'function invoke( {{{\n' > "$T7/bad.js"
    cli deploy "$T7/e1.js" --verb t7js:priv --kind action
    rc_is "[$L] deploy a JS verb" 0
    cli deploy "$T7/e1.js" --verb t7js:pub --kind action --exec public --description "T7 echo"
    rc_is "[$L] deploy a public JS action" 0
    cli ls verbs t7js
    out_has "[$L] ls verbs lists the new verb" t7js:pub
    out_has "[$L] ...with its kind" action
    cli call t7js:pub --input hi
    rc_is "[$L] call an action (kind from discovery)" 0
    out_has "[$L] ...the verb ran" js1:hi
    cli deploy "$T7/fn.js" --verb t7js:fn --kind function --exec public
    cli call t7js:fn
    rc_is "[$L] call a function (a GET from discovery)" 0
    out_has "[$L] ...the function ran" fn:
    cli ls verbs t7js:fn
    out_has "[$L] ls verbs shows a function as a function" function
    cli get t7js:pub/policy
    rc_is "[$L] get a verb property through the data-plane command" 0
    out_has "[$L] ...the policy names the owner" alice
    cli deploy "$T7/bad.js" --verb t7js:bad --kind action
    rc_is "[$L] a script that does not parse is refused (exit 1, 422)" 1
    # authorisation: born private, the owner's token only
    cli RESTACT_TOKEN="$TOKB" call t7js:priv --input x
    rc_is "[$L] bob cannot call alice's private verb (exit 4)" 4
    cli RESTACT_TOKEN="$TOKB" call t7js:pub --input hi
    rc_is "[$L] bob can call the --exec public verb" 0
    cli RESTACT_TOKEN="$TOKB" deploy "$T7/e2.js" --verb t7js:pub --update
    rc_is "[$L] bob cannot --update alice's verb (exit 4)" 4
    cli RESTACT_TOKEN="$TOKB" rm t7js:pub --yes
    rc_is "[$L] bob cannot remove alice's verb (exit 4)" 4
    cli call t7js:pub --input hi
    out_has "[$L] ...alice's verb is unchanged" js1:hi
    cli --url "$B" deploy "$T7/e2.js" --verb t7js:anon --kind action
    rc_is "[$L] an anonymous deploy is refused (exit 4)" 4
    cli ls verbs t7js:anon
    case "$OUT" in *t7js:anon*) bad "[$L] the refused deploy registered a verb" ;; *) ok "[$L] ...nothing was registered" ;; esac
    # --update, --create-only, rm
    cli deploy "$T7/e2.js" --verb t7js:pub --update
    rc_is "[$L] deploy --update" 0
    cli call t7js:pub --input hi
    out_has "[$L] ...the new code runs" js2:hi
    cli deploy "$T7/e1.js" --verb t7js:pub --kind action --create-only
    rc_is "[$L] --create-only on an existing verb is exit 1 (412)" 1
    cli --json deploy "$T7/e1.js" --verb t7js:pub --kind action --create-only
    if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read())["error"]; assert d["exit"] == 1 and d["status"] == 412'; then ok "[$L] ...--json carries status 412"; else bad "[$L] 412 envelope: $(printf '%s' "$OUT" | head -c 200)"; fi
    cli call t7js:pub --input hi
    out_has "[$L] ...the refused create-only changed nothing" js2:hi
    cli deploy "$T7/e1.js" --verb t7js:fresh --kind action --create-only
    rc_is "[$L] --create-only on a free route" 0
    cli rm t7js:fresh
    own_usage "[$L] rm of a verb without --yes and without a terminal"
    cli ls verbs t7js:fresh
    out_has "[$L] ...the verb is still registered" t7js:fresh
    cli rm t7js:fresh --yes
    rc_is "[$L] rm of a verb with --yes" 0
    cli ls verbs t7js:fresh
    case "$OUT" in *t7js:fresh*) bad "[$L] the removed verb is still listed" ;; *) ok "[$L] ...it is gone from discovery" ;; esac
    cli call t7js:fresh --post --input x
    fails_own "[$L] ...calling it fails"
    # a wildcard route, called through an instance
    cli deploy "$T7/who.js" --verb 't7w/{id}:who' --kind function --exec public
    rc_is "[$L] deploy a {id} route" 0
    cli ls verbs t7w
    out_has "[$L] discovery lists the template" '{id}'
    cli call t7w/42:who
    rc_is "[$L] call an instance of a wildcard verb (kind from the template)" 0
    out_has "[$L] ...it ran" who
  fi
  if need_art "$PY_RUNNER" "Python runner" RESTACT_REQUIRE_PY; then
    printf 'def invoke(input):\n    return "py:" + input\n' > "$T7/e.py"
    cli deploy "$T7/e.py" --verb t7py:echo --kind action --exec public
    rc_is "[$L] deploy a Python verb" 0
    cli call t7py:echo --input hi
    rc_is "[$L] call it" 0
    out_has "[$L] ...the Python verb ran" py:hi
  fi
  if need_art "$DEMO_WASM" "the demo example (.wasm)" RESTACT_REQUIRE_DEMO; then
    cli deploy "$DEMO_WASM" --verb t7w:wc --kind action --exec public
    rc_is "[$L] deploy a .wasm verb" 0
    cli call t7w:wc --input 'count a b c d e'
    rc_is "[$L] call it" 0
    out_has "[$L] ...the component ran" 5
    cli deploy "$DEMO_WASM" --verb t7w:wc --kind action --create-only
    rc_is "[$L] --create-only on an existing .wasm verb is exit 1" 1
    cli deploy "$DEMO_WASM" --verb t7w:wc --update
    rc_is "[$L] --update of a .wasm verb" 0
  fi
  cli deploy "$T7/v.rb" --verb t7x:rb --kind action
  own_usage "[$L] an unknown extension is a usage error"
}

t8_real() {
  local L="$1"; shift
  local TOKA TOKB TOKC TOKOP B="http://127.0.0.1:$P" doc CK
  TOKA="$(mint alice)"; TOKB="$(mint bob)"; TOKC="$(mint carol)"; TOKOP="$(mint t8op)"

  say "[$L] T8: admin commands on a host that configures none are exit 3"
  doc="$(curl -s "localhost:$P/.well-known/restact")"
  case "$doc" in *admin-reset*|*admin-reown*|*admin-checkpoint*) bad "[$L] precondition: this host advertises an admin token" ;; *) ok "[$L] precondition: no admin token is advertised" ;; esac
  cli put t8/keep "$T7/data.json"
  cli admin reset --yes;      rc_is "[$L] admin reset without admin-reset is exit 3" 3
  cli admin checkpoint;       rc_is "[$L] admin checkpoint without admin-checkpoint is exit 3" 3
  cli admin reown --from alice --to bob --path t8 --dry-run; rc_is "[$L] admin reown without admin-reown is exit 3" 3
  cli get t8/keep;            rc_is "[$L] ...and nothing was wiped" 0

  say "[$L] T8: history and rollback on restactd"
  if need_art "$JS_RUNNER" "JavaScript runner" RESTACT_REQUIRE_JS; then
    local i
    for i in 1 2 3; do printf 'function invoke(i){ return "t8v%s:"+i; }\n' "$i" > "$T7/t8e$i.js"; done
    cli put t8js "$T7/data.json"
    cli deploy "$T7/t8e1.js" --verb t8js:act --kind action
    rc_is "[$L] deploy v1" 0
    cli deploy "$T7/t8e2.js" --verb t8js:act --update
    rc_is "[$L] --update to v2" 0
    cli deploy "$T7/t8e3.js" --verb t8js:act --update
    rc_is "[$L] --update to v3" 0
    cli call t8js:act --input x;  out_has "[$L] v3 is live" t8v3:x
    local HJ; HJ="$(curl_auth "$TOKA" -s "$B/act/t8js:act/history")"
    hj() { printf '%s' "$HJ" | python3 -I -c 'import sys,json; d=json.load(sys.stdin); print(d["history"][int(sys.argv[1])].get(sys.argv[2], ""))' "$1" "$2"; }
    eq "[$L] precondition: the ring holds the two superseded versions" 2 "$(printf '%s' "$HJ" | python3 -I -c 'import sys,json; print(len(json.load(sys.stdin)["history"]))')"
    local S1 S2; S1="$(hj 0 sourceSha256)"; S2="$(hj 1 sourceSha256)"
    cli history t8js:act
    rc_is "[$L] history" 0
    out_has "[$L] history lists the newest superseded version (v2)" "${S1:0:10}"
    out_has "[$L] history lists the older one (v1)" "${S2:0:10}"
    out_has "[$L] history names the deployer" alice
    rowidx() { printf '%s\n' "$OUT" | awk -v k="$1" 'index($0,k){print $1; exit}'; }
    eq "[$L] the newest superseded version is row 1" 1 "$(rowidx "${S1:0:10}")"
    eq "[$L] the older one is row 2" 2 "$(rowidx "${S2:0:10}")"
    cli --json history t8js:act
    if printf '%s' "$OUT" | S1="$S1" python3 -I -c 'import sys,os,json; assert os.environ["S1"] in json.dumps(json.loads(sys.stdin.read()))'; then ok "[$L] history --json"; else bad "[$L] history --json: $(printf '%s' "$OUT" | head -c 200)"; fi
    # authorization: history needs write on the verb
    cli RESTACT_TOKEN="$TOKB" history t8js:act;                    rc_is "[$L] bob cannot read alice's verb history (exit 4)" 4
    cli RESTACT_TOKEN="$TOKB" rollback t8js:act --to 2 --yes;      rc_is "[$L] bob cannot roll alice's verb back (exit 4)" 4
    cli call t8js:act --input x;  out_has "[$L] ...the verb is unchanged" t8v3:x
    cli rollback t8js:act --to 2
    own_usage "[$L] rollback without --yes and without a terminal"
    cli call t8js:act --input x;  out_has "[$L] ...nothing changed" t8v3:x
    cli rollback t8js:act --to 9 --yes;  own_usage "[$L] rollback --to 9 (out of range) is refused"
    cli rollback t8js:act --to 2 --yes
    rc_is "[$L] rollback --to 2 (by index) to v1" 0
    cli call t8js:act --input x;  out_has "[$L] ...v1 is live again" t8v1:x
    HJ="$(curl_auth "$TOKA" -s "$B/act/t8js:act/history")"
    S1="$(hj 0 sourceSha256)"
    cli rollback t8js:act --to "${S1:0:12}" --yes
    rc_is "[$L] rollback by a hash prefix" 0
    cli call t8js:act --input x;  out_has "[$L] ...the version with that hash is live (v3, the one rolled back from)" t8v3:x
    cli rollback t8js:act --to 1 --yes
    cli call t8js:act --input x;  out_has "[$L] roll-forward and back again: index 1 flips the two newest" t8v1:x
  fi

  say "[$L] T8: events tail on restactd (SSE_MAX_SECS=2, admin features on)"
  CK="$TMP/ckpt.$RANDOM"
  start_host RESTACT_SSE_MAX_SECS=2 RESTACT_ADMIN_RESET=sub:t8op RESTACT_ADMIN_REOWN=sub:t8op RESTACT_ADMIN_CHECKPOINT=sub:t8op RESTACT_CHECKPOINT_DIR="$CK" "$@" || return
  cli put t8/room "$T7/data.json"
  rc_is "[$L] t8/room exists" 0
  sigtail_start "$SIG.r" '"event"' 3 60 --json events tail t8/room
  sleep 1
  printf '{"n":"2"}' > "$T7/n2.json"; printf '{"n":"3"}' > "$T7/n3.json"
  cli put t8/room "$T7/n2.json"
  sleep 4   # two stream lifetimes: the tail must have reconnected with Last-Event-ID
  cli put t8/room "$T7/n3.json"
  sigtail_finish "$SIG.r"
  eq "[$L] events tail --json across reconnects: SIGINT is exit 130" 130 "$RC"
  [ -z "$SIGNOHIT" ] && ok "[$L] three events arrived" || bad "[$L] only some events arrived: $(printf '%s' "$OUT" | head -c 400)"
  if printf '%s\n' "$OUT" | python3 -I -c '
import sys, json
ev = [json.loads(l) for l in sys.stdin.read().split("\n") if l]
ids = [int(e["id"]) for e in ev]
assert len(ev) == 3, ev
assert ids == sorted(set(ids)), ids
assert [e["event"] for e in ev] == ["onCreate", "onChange", "onChange"], ev
assert all("t8/room" in e["data"] for e in ev), ev'; then ok "[$L] each event arrived once, in order, with ids strictly increasing (nothing lost or repeated over the reconnect)"; else bad "[$L] events: $(printf '%s' "$OUT" | head -c 500)"; fi
  local ID1; ID1="$(printf '%s\n' "$OUT" | python3 -I -c 'import sys,json; print(json.loads(sys.stdin.read().split("\n")[0])["id"])')"
  sigtail_run "$SIG.s" '"event"' 2 30 --json events tail t8/room --after "$ID1"
  eq "[$L] events tail --after ID: SIGINT is exit 130" 130 "$RC"
  if printf '%s\n' "$OUT" | ID1="$ID1" python3 -I -c '
import sys, json, os
ev = [json.loads(l) for l in sys.stdin.read().split("\n") if l]
assert [e["event"] for e in ev] == ["onChange", "onChange"] and all(int(e["id"]) > int(os.environ["ID1"]) for e in ev), ev' ; then ok "[$L] --after ID replays only what followed it"; else bad "[$L] --after ID: $(printf '%s' "$OUT" | head -c 400)"; fi
  cli RESTACT_TOKEN=not-a-valid-token events tail t8/room
  rc_is "[$L] events tail with a bad token is exit 4" 4
  CLI_TMO=30 cli events tail t8/nope --timeout 3
  fails_own "[$L] events tail of an object that does not exist fails (no stream)"

  say "[$L] T8: admin on restactd"
  STDIN_DATA="$TOKOP"$'\n' cli context add op --url "$B" --token-stdin; unset STDIN_DATA
  doc="$(curl -s "localhost:$P/.well-known/restact")"
  for f in admin-reset admin-reown admin-checkpoint; do case "$doc" in *"$f"*) ok "[$L] $f is advertised" ;; *) bad "[$L] $f not advertised" ;; esac; done
  cli put t8/room "$T7/n2.json"
  # a caller that is not the operator
  cli admin checkpoint;                                   rc_is "[$L] alice is not the operator: admin checkpoint is exit 4" 4
  cli admin reset --yes;                                  rc_is "[$L] alice is not the operator: admin reset is exit 4" 4
  cli admin reown --from alice --to bob --path t8 --dry-run; rc_is "[$L] alice is not the operator: admin reown is exit 4" 4
  cli get t8/room;                                        rc_is "[$L] ...nothing was wiped" 0
  [ -z "$(ls "$CK" 2>/dev/null)" ] && ok "[$L] ...and no snapshot was taken" || bad "[$L] a snapshot exists: $(ls "$CK")"
  # reset needs --yes, even on a terminal
  cli --context op admin reset
  own_usage "[$L] admin reset without --yes (no terminal)"
  ptycli $'y\n' --context op admin reset
  rc_is "[$L] admin reset on a terminal: y is not enough (exit 2)" 2
  cli get t8/room;                                        rc_is "[$L] ...the store was not reset" 0
  # checkpoint
  cli --context op admin checkpoint
  rc_is "[$L] admin checkpoint as the operator" 0
  out_has "[$L] ...names the snapshot" checkpoint-
  [ -n "$(ls "$CK" 2>/dev/null | grep '^checkpoint-')" ] && ok "[$L] ...a snapshot directory exists under RESTACT_CHECKPOINT_DIR" || bad "[$L] no snapshot in $CK"
  # reown --dry-run
  cli RESTACT_TOKEN="$TOKB" put t8/own/a "$T7/open.json"
  rc_is "[$L] bob owns t8/own/a" 0
  cli --context op admin reown --from bob --to carol --path t8/own --subtree --dry-run
  rc_is "[$L] admin reown --dry-run" 0
  all_has "[$L] ...the plan names the old owner" bob
  all_has "[$L] ...and the new one" carol
  cli --context op --json admin reown --from bob --to carol --path t8/own --subtree --dry-run
  if printf '%s' "$OUT" | python3 -I -c 'import sys,json; d=json.loads(sys.stdin.read()); assert d["dryRun"] is True and d["objects"] == 1, d'; then ok "[$L] admin reown --json prints the server's plan (1 object, dryRun)"; else bad "[$L] reown plan: $(printf '%s' "$OUT" | head -c 300)"; fi
  cli --context op --json admin reown --from bob --to carol --path t8/own --subtree --dry-run
  if printf '%s' "$OUT" | python3 -I -c 'import sys,json; assert json.loads(sys.stdin.read())["objects"] == 1'; then ok "[$L] ...and a second dry run plans the same move (nothing was changed)"; else bad "[$L] second dry run: $(printf '%s' "$OUT" | head -c 300)"; fi
  cli RESTACT_TOKEN="$TOKB" put t8/own/a "$T7/n2.json"
  rc_is "[$L] ...bob can still write his object" 0
  cli RESTACT_TOKEN="$TOKC" put t8/own/a "$T7/n3.json"
  rc_is "[$L] ...and carol cannot (exit 4)" 4
  # reset --yes
  cli --context op admin reset --yes
  rc_is "[$L] admin reset --yes as the operator" 0
  cli get t8/room;                                        rc_is "[$L] ...the objects are gone (exit 1)" 1
  cli get t8/own/a;                                       rc_is "[$L] ...all of them" 1
  [ -n "$(ls "$CK" 2>/dev/null | grep '^checkpoint-')" ] && ok "[$L] ...the snapshot survived the reset" || bad "[$L] the snapshot is gone"
  cli --context op admin checkpoint
  rc_is "[$L] the host still checkpoints after a reset" 0
}

# ---- 4c. HTTP verbs against restactd, both backends ---------------------------------------------
# A host with the switch off does not offer the token, so the flags are refused locally. With it on (the default),
# the deploy is stored and discovery reports its httpVerb.
t27_real() {
  local L="$1" doc
  [ -n "$JS_RUNNER" ] || { need_art "$JS_RUNNER" "JavaScript runner" RESTACT_REQUIRE_JS; return; }
  printf 'function invoke(i){ return "x"; }\n' > "$T7/hv.js"
  say "[$L] HTTP verbs on a host with the switch off: refused locally, and --runs-as caller deploys"
  start_host RESTACT_VERB_HTTP_HANDLERS=0 "${@:2}" || return
  cli --context real discover --raw
  case "$OUT" in *verb-http-handler*) bad "[$L] a host with the switch off advertises verb-http-handler (the refusal cells would be vacuous)" ;; *) ok "[$L] a host with the switch off does not advertise verb-http-handler" ;; esac
  cli --context real put t27a "$T7/data.json"
  cli --context real deploy "$T7/hv.js" --verb t27a:hv --kind function --exec public --http
  rc_is "[$L] --http with the switch off is exit 3" 3
  err_has "[$L] ...naming the feature" verb-http-handler
  cli --context real ls verbs t27a
  case "$OUT" in *t27a:hv*) bad "[$L] the refused deploy left a verb behind" ;; *) ok "[$L] ...nothing was deployed" ;; esac
  cli --context real deploy "$T7/hv.js" --verb t27a:rc --kind function --exec public --runs-as caller
  rc_is "[$L] deploy --runs-as caller on the real host" 0
  cli --context real call t27a:rc
  rc_is "[$L] ...and it runs" 0
  out_has "[$L] ...answering" x

  say "[$L] HTTP verbs with the switch on: deploy stores the declaration, discovery reports it"
  start_host RESTACT_VERB_HTTP_HANDLERS=1 RESTACT_VERB_HTTP_REQUEST_HEADERS=x-event-type "${@:2}" || return
  doc="$(curl -s "localhost:$P/.well-known/restact")"
  case "$doc" in *verb-http-handler*) ok "[$L] the switch is on (verb-http-handler is advertised)" ;; *) bad "[$L] verb-http-handler is not advertised with RESTACT_VERB_HTTP_HANDLERS=1"; return ;; esac
  cli --context real put t27b "$T7/data.json"
  cli --context real deploy "$T7/hv.js" --verb t27b:feed --kind function --exec public --http \
    --request-header x-event-type --http-produces text/csv --redirects same-origin
  rc_is "[$L] deploy with every HTTP flag" 0
  cli --context real --json discover
  if printf '%s' "$OUT" | python3 -I -c '
import sys, json
d = json.loads(sys.stdin.read())
v = [x for x in d["verbs"] if x["route"] == "t27b:feed"][0]["verb"]["httpVerb"]
assert v["requestHeaders"] == ["x-event-type"], v
assert "text/csv" in v["produces"], v
assert v["redirects"] == "same-origin", v'; then ok "[$L] discovery reports the flags as deployed"; else bad "[$L] httpVerb in discovery: $(printf '%s' "$OUT" | head -c 300)"; fi
  cli --context real deploy "$T7/hv.js" --verb t27b:out --kind function --exec public --http --request-header x-not-in-the-ceiling
  rc_is "[$L] a header outside the host's ceiling is the host's 400 (exit 1)" 1
  cli --context real ls verbs t27b
  case "$OUT" in *t27b:out*) bad "[$L] a deploy the host refused is listed" ;; *) ok "[$L] ...and nothing was deployed" ;; esac
  cli --context real call t27b:feed --header x-event-type=push --header x-other=1
  own_usage "[$L] call: an undeclared header is refused from the host's own discovery"
  err_has "[$L] ...listing the declared name" x-event-type
}

# ---- 4d. invocation write scope (restact#1847, feature invocation-write-scope) -------------------
# --write-scope / --write-scope-none on call, put and rm against restactd: an out-of-scope write is the host's 403 (exit 4)
# and leaves nothing behind, an in-scope write lands, the segment boundary holds, local refusals send nothing, and the token-less host refusal (exit 3) is covered by the cargo mock-host test.
t1847_real() {
  local L="$1" doc
  # A usage error from clap's own argument parsing would pass a usage-error cell for the wrong reason: it must be the option's validation.
  known_opt() { case "$ERR" in *"unexpected argument"*) bad "$1: refused by clap's argument parsing, not the option's validation" ;; *) ok "$1: refused by the option's own validation" ;; esac; }
  local REFUSAL="outside this request's write scope"
  say "[$L] write scope: --write-scope / --write-scope-none on restactd"
  start_host "${@:2}" || return
  doc="$(curl -s "localhost:$P/.well-known/restact")"
  case "$doc" in *invocation-write-scope*) ok "[$L] the host advertises invocation-write-scope" ;; *) bad "[$L] invocation-write-scope is not advertised (every cell below is vacuous)"; return ;; esac
  cli --context real put --write-scope t1847/a t1847/a/doc "$T7/data.json"
  rc_is "[$L] put inside the scope" 0
  cli --context real get t1847/a/doc
  rc_is "[$L] ...the object was written" 0
  cli --context real put --write-scope t1847/a t1847/b "$T7/data.json"
  rc_is "[$L] put outside the scope is the host's 403 (exit 4)" 4
  err_has "[$L] ...with the host's refusal detail" "$REFUSAL"
  cli --context real get t1847/b
  rc_is "[$L] ...and nothing was stored" 1
  cli --context real put --write-scope t1847/a t1847/a0 "$T7/data.json"
  rc_is "[$L] a sibling that only shares the prefix text is outside (segment boundary)" 4
  cli --context real put --write-scope-none t1847/a/doc2 "$T7/data.json"
  rc_is "[$L] --write-scope-none refuses a put" 4
  err_has "[$L] ...with the host's refusal detail" "$REFUSAL"
  cli --context real rm --yes --write-scope-none t1847/a/doc
  rc_is "[$L] --write-scope-none refuses an rm" 4
  cli --context real get t1847/a/doc
  rc_is "[$L] ...the object is still there" 0
  cli --context real rm --yes --write-scope t1847/b t1847/a/doc
  rc_is "[$L] rm outside the scope is exit 4" 4
  err_has "[$L] ...with the host's refusal detail" "$REFUSAL"
  cli --context real rm --yes --write-scope t1847/a t1847/a/doc
  rc_is "[$L] rm inside the scope" 0
  cli --context real put --write-scope t1847/x --write-scope t1847/a t1847/a/doc3 "$T7/data.json"
  rc_is "[$L] a two-member scope holds the second member" 0
  cli --context real put --write-scope /t1847/a t1847/a/doc4 "$T7/data.json"
  rc_is "[$L] a leading slash is refused locally" 2
  known_opt "[$L] leading slash"
  cli --context real get t1847/a/doc4
  rc_is "[$L] ...and nothing was sent" 1
  cli --context real put --write-scope t1847/a/ t1847/a/doc4 "$T7/data.json"
  rc_is "[$L] a trailing slash is refused locally, not widened" 2
  known_opt "[$L] trailing slash"
  err_has "[$L] ...naming the form without the slash" '"t1847/a"'
  cli --context real put --write-scope 't1847/my docs' 't1847/my docs/d1' "$T7/data.json"
  rc_is "[$L] a member with a space is sent encoded and holds its object" 0
  cli --context real put --write-scope 't1847/my docs' 't1847/my docs2' "$T7/data.json"
  rc_is "[$L] ...and the segment boundary holds for it" 4
  cli --context real put --write-scope t1847/a --write-scope-none t1847/a/doc4 "$T7/data.json"
  rc_is "[$L] --write-scope with --write-scope-none is a usage error" 2
  known_opt "[$L] exclusivity"
  if [ -n "$JS_RUNNER" ]; then
    printf 'function invoke(i){ return "x"; }\n' > "$T7/ws.js"
    cli --context real put t1847a "$T7/data.json" # strict binding: the verb's object must exist
    cli --context real deploy "$T7/ws.js" --verb t1847a:fn --kind function --exec public
    cli --context real call --write-scope t1847a --write-scope t1847b t1847a:fn
    rc_is "[$L] a scoped call of a function succeeds" 0
    case "$ERR" in *Restact-Write-Scope*|*restact-write-scope*) bad "[$L] a host that echoes drew an echo warning: $ERR" ;; *) [ "$RC" = 0 ] && ok "[$L] ...and the echo was present (no warning)" || bad "[$L] ...no echo check without a successful scoped call" ;; esac
  else need_art "$JS_RUNNER" "JavaScript runner" RESTACT_REQUIRE_JS; fi

}

# ---- 4e. grant contexts against restactd, both backends -----------------------------------------------
# A grant context is a read-only (or --write) delegation held by a client actor: `grant create` makes and
# redeems the grant with the user's own token, and every later command exchanges the stored secret for a
# short-lived token under a file lock.
sec_of() { sed -n 's/^secret = "\(.*\)"/\1/p' "$CFGDIR/grants/$1.toml" 2>/dev/null; }
gid_of() { sed -n 's/^grant_id = "\(.*\)"/\1/p' "$CFGDIR/grants/$1.toml" 2>/dev/null; }
grant_real() {
  local L="$1" tok base="http://127.0.0.1:$P" sec gid i pids=() n bad_runs=0 prov
  tok="$(mint alice)"
  say "[$L] grant contexts: create, a read-only grant refuses a write, --write, parallel runs, rm"
  start_host "${@:2}" || return
  printf '{"n":1}' > "$T7/gdata.json"
  cli --context real put gdemo "$T7/gdata.json"
  rc_is "[$L] grant: the user writes the object" 0
  cli --context real grant create agent --label cli-test
  rc_is "[$L] grant create (read-only by default)" 0
  err_has "[$L] grant create: the storage warning is on stderr" "may be able to read"
  sec="$(sec_of agent)"; gid="$(gid_of agent)"
  [ -n "$sec" ] && [ -n "$gid" ] && ok "[$L] the secret and grant id are in grants/agent.toml" || bad "[$L] grants/agent.toml lacks the secret or the grant id"
  case "$ALL" in *"$sec"*) bad "[$L] grant create printed the secret" ;; *) ok "[$L] grant create prints no secret" ;; esac
  mode_is "[$L] the grant file" "$CFGDIR/grants/agent.toml" 600
  mode_is "[$L] the grants directory" "$CFGDIR/grants" 700
  file_hasnt "[$L] config.toml holds no secret" "$CFG" "$sec"
  file_has "[$L] config.toml has the ordinary context" "$CFG" "[contexts.agent]"

  cli --context agent get gdemo
  rc_is "[$L] a read under the grant works" 0
  cli --context agent put gdemo "$T7/gdata.json"
  rc_is "[$L] a write under a read-only grant is refused" 4
  [ "$(sec_of agent)" != "$sec" ] && ok "[$L] the secret rotated on use" || bad "[$L] the secret did not rotate"
  cli --context agent context show agent
  case "$OUT" in *"$gid"*) ok "[$L] context show names the grant" ;; *) bad "[$L] context show lacks the grant id: $OUT" ;; esac
  case "$ALL" in *"$(sec_of agent)"*) bad "[$L] context show printed the secret" ;; *) ok "[$L] context show prints no secret" ;; esac

  cli --context real grant create agentw --write
  rc_is "[$L] grant create --write" 0
  cli --context agentw put gdemo "$T7/gdata.json"
  rc_is "[$L] a write under a --write grant works" 0
  prov="$(curl_auth "$tok" "$base/act/gdemo?meta=provenance")"
  case "$prov" in *client:*) ok "[$L] provenance shows the client actor" ;; *) bad "[$L] provenance lacks client: $prov" ;; esac

  for i in $(seq 1 20); do
    env -i PATH="$PATH" HOME="$HOMED" RESTACT_CONFIG="$CFG" "$CLI" --context agent get gdemo >/dev/null 2>"$TMP/par.$i" &
    pids+=($!)
  done
  for i in "${!pids[@]}"; do wait "${pids[$i]}" || { bad_runs=$((bad_runs+1)); head -c 200 "$TMP/par.$((i+1))" >&2; }; done
  eq "[$L] 20 parallel runs on one grant context all succeed" 0 "$bad_runs"
  cli --context agent get gdemo
  rc_is "[$L] the grant is still live after the parallel runs" 0
  cli --context real grant ls
  out_has "[$L] grant ls lists the grant" "$gid"

  sec="$(sec_of agent)"
  cli --context real grant rm agent --yes
  rc_is "[$L] grant rm" 0
  [ ! -e "$CFGDIR/grants/agent.toml" ] && ok "[$L] grant rm drops the local secret" || bad "[$L] grants/agent.toml survived grant rm"
  cli --context agent get gdemo
  rc_is "[$L] after grant rm the next call fails locally" 2
  local code
  code="$(curl -s -o /dev/null -w '%{http_code}' -X POST "$base/act/tokens/exchange" \
    --data-urlencode "grant_type=urn:ietf:params:oauth:grant-type:token-exchange" --data-urlencode "subject_token=$gid" \
    --data-urlencode "subject_token_type=urn:restact:params:oauth:token-type:grant" --data-urlencode "actor_token=$sec" \
    --data-urlencode "actor_token_type=urn:restact:params:oauth:token-type:grant-secret")"
  eq "[$L] the host revoked the grant (the old secret no longer exchanges)" 401 "$code"

  say "[$L] grant create on a host with delegation off is exit 3"
  start_host RESTACT_DELEGATION=off "${@:2}" || return
  cli --context real grant create agentoff
  rc_is "[$L] grant create with delegation off" 3
  [ ! -e "$CFGDIR/grants/agentoff.toml" ] && ok "[$L] nothing was stored" || bad "[$L] a grant file exists for the refused create"
}

host_section() { # host_section LABEL [extra env...]
  local label="$1"; shift
  say "restactd [$label]: HS256 auth on, strict binding"
  test_host_kill_port "$P" 'restactd*'
  start_host "$@" || return
  local tok doc
  tok="$(mint alice)"
  doc="$(curl -s "localhost:$P/.well-known/restact")"
  rm -rf "$CFGDIR"
  STDIN_DATA="$tok"$'\n' cli context add real --url "http://127.0.0.1:$P" --token-stdin --use; unset STDIN_DATA
  rc_is "[$label] context add real" 0

  cli discover
  rc_is "[$label] discover (human)" 0
  out_has "[$label] discover shows the object binding" strict
  local f missing=
  for f in $(printf '%s' "$doc" | python3 -I -c 'import sys,json; print(" ".join(json.load(sys.stdin)["service"]["features"]))'); do
    case "$OUT" in *"$f"*) ;; *) missing="$missing $f" ;; esac
  done
  [ -z "$missing" ] && ok "[$label] discover (human) lists every advertised feature" || bad "[$label] discover (human) lacks features:$missing"
  has_ctl "$ALL" && bad "[$label] discover output has control bytes" || ok "[$label] discover output is clean"

  cli --json discover
  rc_is "[$label] discover --json" 0
  if printf '%s' "$OUT" | DOC="$doc" python3 -I -c '
import sys, os, json
d = json.loads(sys.stdin.read())          # exactly one document
t = json.dumps(d)
for f in json.loads(os.environ["DOC"])["service"]["features"]:
    assert f in t, f
assert "strict" in t'; then ok "[$label] discover --json is one JSON document carrying the features and binding"; else bad "[$label] discover --json: $(printf '%s' "$OUT" | head -c 200)"; fi

  cli discover --raw
  rc_is "[$label] discover --raw" 0
  if printf '%s' "$OUT" | DOC="$doc" python3 -I -c '
import sys, os, json
assert json.loads(sys.stdin.read()) == json.loads(os.environ["DOC"])'; then ok "[$label] discover --raw is the server's document"; else bad "[$label] discover --raw differs from the served document"; fi

  cli --context nosuch discover
  rc_is "[$label] unknown context is exit 2" 2

  t7_real "$label"
  t8_real "$label" "$@"
  t27_real "$label" "$@"
  t1847_real "$label" "$@"
  grant_real "$label" "$@"
}

host_section in-process
host_section process RESTACT_ISOLATION=process
stop_host

echo
echo "cli-test: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
