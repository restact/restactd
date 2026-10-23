#!/usr/bin/env bash
# Port knob + port-scoped cleanup (restact#300): RESTACT_TEST_PORT, default 8080.
. "$(dirname "${BASH_SOURCE[0]}")/lib/test-host.sh"; test_host_preflight
# The `restact` client CLI skeleton (restact#486, design: oss-readiness cli.md section 3, task T6).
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
# Knobs: RESTACTD_BIN / RESTACT_BIN override the binaries (default target/debug/...);
# RESTACT_CLI_TEST_NO_BUILD=1 skips the cargo builds (and the --version build-variant section).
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
CTRL="$TMP/ctrl"; FLOG="$TMP/fixture.log"; HLOG="$TMP/host.log"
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
mode_is() { local m; m="$(stat -c %a "$2" 2>/dev/null)"; [ "$m" = "$3" ] && ok "$1 (mode $m)" || bad "$1: $2 is mode '$m', wanted $3"; }
eq() { [ "$2" = "$3" ] && ok "$1" || bad "$1: wanted '$2', got '$3'"; }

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
  cargo build -p restact >"$TMP/b4.log" 2>&1
  out="$("$CLI" --version 2>&1)"
  case "$out" in "restact dev "*) ok "the plain rebuild is dev again" ;; *) bad "plain rebuild version: $out" ;; esac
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
import sys, json, time, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
ctrl, log, p1, p2 = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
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
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        for k, v in extra:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        port = self.server.server_address[1]
        note("%d %s %s %s" % (port, self.command, self.path, self.headers.get("Authorization", "-")))
        if port == p2:
            return self.reply(200, b"landed", "text/plain")
        m = mode()
        problem = lambda code, detail: json.dumps({"type": "about:blank", "title": "t", "status": code, "detail": detail}).encode()
        if m == "ok":
            return self.reply(200, json.dumps(DOC).encode())
        if m == "ansi":
            return self.reply(200, json.dumps(EVIL).encode())
        if m == "redirect":
            return self.reply(302, b"", "text/plain", [("Location", "http://127.0.0.1:%d/landing" % p2)])
        if m in ("s401", "s403", "s500", "s501"):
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
python3 -I -c "$FIXTURE_PY" "$CTRL" "$FLOG" "$P1" "$P2" >"$TMP/fixture.out" 2>&1 &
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
fmode stall; t0=$(date +%s); cli --timeout 2 discover; t1=$(date +%s)
rc_is "a stalled server is exit 5 at --timeout" 5
[ $((t1-t0)) -le 15 ] && ok "the timeout fired promptly (${t1}-${t0}s)" || bad "the timeout took $((t1-t0))s"
fmode ok
cli --url "http://127.0.0.1:$DEAD" discover; rc_is "connection refused is exit 5" 5

say "hostile server: the response body is capped"
fmode huge; : > "$FLOG"; t0=$(date +%s)
cli --max-bytes 4096 discover
t1=$(date +%s)
rc_is "a body over --max-bytes is exit 5" 5
[ $((t1-t0)) -le 30 ] && ok "the cap stopped the read promptly" || bad "reading took $((t1-t0))s"
sent=; for _ in $(seq 1 50); do sent="$(grep '^SENT ' "$FLOG" | tail -1 | cut -d' ' -f2)"; [ -n "$sent" ] && break; sleep 0.1; done
if [ -z "$sent" ]; then bad "the fixture never saw the client drop the connection (huge intercept did not fire or the client kept reading)"
elif [ "$sent" -lt $((32<<20)) ]; then ok "the server was cut off after $sent bytes, far below the 1 GiB it offered"
else bad "the client read $sent bytes against a 4096-byte cap"; fi
# A body with no Content-Length (chunked, or ended by the connection closing) is capped as it streams.
for m in chunked close; do
  fmode "$m"; : > "$FLOG"; t0=$(date +%s)
  cli --max-bytes 4096 discover
  t1=$(date +%s)
  rc_is "[$m, no Content-Length] a body over --max-bytes is exit 5" 5
  [ $((t1-t0)) -le 30 ] && ok "[$m] the cap stopped the read promptly" || bad "[$m] reading took $((t1-t0))s"
  sent=; for _ in $(seq 1 50); do sent="$(grep '^SENT ' "$FLOG" | tail -1 | cut -d' ' -f2)"; [ -n "$sent" ] && break; sleep 0.1; done
  if [ -z "$sent" ]; then bad "[$m] the fixture never saw the client drop the connection (intercept did not fire or the client kept reading)"
  elif [ "$sent" -lt $((32<<20)) ]; then ok "[$m] the server was cut off after $sent bytes, far below the 256 MiB it offered"
  else bad "[$m] the client read $sent bytes against a 4096-byte cap"; fi
done
fmode trickle; : > "$FLOG"; t0=$(date +%s)
cli --timeout 2 discover
t1=$(date +%s)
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

# ---- 4. discover against restactd, both backends ---------------------------------------------
start_host() { # start_host [extra env...]
  stop_host
  DATA="$TMP/data.$RANDOM"; mkdir -p "$DATA"
  env RESTACT_JWT_SECRET="$SECRET" RESTACT_OBJECT_BINDING=strict RESTACT_DATA_DIR="$DATA" "$@" "$HOSTBIN" >"$HLOG" 2>&1 &
  HOST=$!
  for _ in $(seq 1 3000); do curl -sf "localhost:$P/healthz" >/dev/null 2>&1 && return 0; sleep 0.1; done
  bad "restactd did not come up: $(tail -3 "$HLOG")"; return 1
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
}

host_section in-process
host_section process RESTACT_ISOLATION=process
stop_host

echo
echo "cli-test: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
