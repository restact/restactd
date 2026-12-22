#!/usr/bin/env bash
# T6 contract test for scripts/release/smoke.sh (red until it exists): argument handling and failure
# propagation against a fake extracted-tarball whose bin/restactd is a stub. The real smoke against a
# real build is the implementer's local R1 gate. Contract:
#   smoke.sh <restactd tarball> --flavour slim|full [--client <restact tarball>] [<conformance tarball>]
#   exit 2 on a usage error (no args, unknown flavour, missing tarball); non-zero on any failed check;
#   extracts to a temp prefix, runs bin/restactd from a cwd that is neither the repo nor the prefix, with
#   Portable to macOS: no GNU-only flags, no hard sha256sum dependency (shasum -a 256 fallback).
#   RESTACT_BIND=127.0.0.1:$RESTACT_TEST_PORT, and checks `--version` (version token, features=none|openbao,otel,postgres).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
SMOKE="$here/smoke.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/smoke-test.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

if [ ! -f "$SMOKE" ]; then bad "scripts/release/smoke.sh exists"; echo "smoke-test: FAIL"; exit 1; fi
# A free port unless one is given: smoke.sh's fixed default is shared by every run on the machine, and two runs at
# once answer each other's health checks.
RESTACT_TEST_PORT="${RESTACT_TEST_PORT:-$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')}"
export RESTACT_TEST_PORT

# mk NAME VERSION FEATURES [REPORTED_VERSION] [COMMIT] -> tarball path. VERSION names the tarball; the stub reports
# REPORTED_VERSION (default VERSION) and COMMIT (default a valid 7 hex), the shipped runners and their matching
# js-runner=/py-runner= tokens, so a row fails only on the check it targets. The stub logs cwd + RESTACT_BIND + argv,
# then fails to boot.
mk() {
  local n="$1" feat="$3" rep="${4:-$2}" com="${5:-abc123f}" top="restactd-v$2-x86_64-unknown-linux-gnu"
  local jsh pyh
  mkdir -p "$tmp/$n/$top/bin" "$tmp/$n/$top/share/restactd/runners"
  printf 'js\n' >"$tmp/$n/$top/share/restactd/runners/js_runner.wasm"; printf 'py\n' >"$tmp/$n/$top/share/restactd/runners/py_runner.wasm"
  jsh="$(python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$tmp/$n/$top/share/restactd/runners/js_runner.wasm")"
  pyh="$(python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$tmp/$n/$top/share/restactd/runners/py_runner.wasm")"
  cat >"$tmp/$n/$top/bin/restactd" <<S
#!/bin/sh
{ echo "argv=\$*"; echo "cwd=\$PWD"; echo "bind=\${RESTACT_BIND:-}"; } >>"$tmp/$n.log"
case "\$1" in --version) echo "restactd $rep commit=$com target=x86_64-unknown-linux-gnu profile=release features=$feat js-runner=$jsh py-runner=$pyh"; exit 0 ;; esac
echo "stub: refusing to boot" >&2; exit 1
S
  chmod 0755 "$tmp/$n/$top/bin/restactd"
  tar -czf "$tmp/$n.tar.gz" -C "$tmp/$n" "$top"; echo "$tmp/$n.tar.gz"
}
# run a command with a 120 s limit without GNU timeout (macOS lacks it): a background watchdog kills the job
limited() { # outfile cmd...: exit status of cmd, 124 on timeout
  local o="$1"; shift
  "$@" >"$o" 2>&1 & local p=$!
  ( sleep 120; kill "$p" 2>/dev/null ) >/dev/null 2>&1 & local w=$!
  wait "$p" 2>/dev/null; local c=$?
  kill "$w" 2>/dev/null; wait "$w" 2>/dev/null
  [ "$c" -lt 128 ] || c=124
  return "$c"
}
rc() { local c=0; ( cd "$tmp" && limited "$tmp/out" bash "$SMOKE" "$@" ) || c=$?; echo "$c"; }

[ "$(rc)" = 2 ] && ok "no arguments exits 2" || bad "no arguments must exit 2"
t="$(mk good 0.1.0 none)"
[ "$(rc "$t" --flavour bogus)" = 2 ] && ok "unknown flavour exits 2" || bad "unknown flavour must exit 2"
[ "$(rc "$tmp/missing.tar.gz" --flavour slim)" = 2 ] && ok "missing tarball exits 2" || bad "missing tarball must exit 2"
[ "$(rc "$t")" = 2 ] && ok "missing --flavour exits 2" || bad "missing --flavour must exit 2"

# the stub can --version but never boots: the smoke must fail, and must have actually driven the stub
c="$(rc "$t" --flavour slim)"
[ "$c" != 0 ] && [ "$c" != 2 ] && ok "a host that will not boot fails the smoke (exit $c)" || bad "unbootable stub must fail with 1, got $c"
if [ -f "$tmp/good.log" ]; then
  grep -q '^argv=--version' "$tmp/good.log" && ok "smoke ran the stub with --version (intercept fired)" || bad "stub never saw --version"
  grep -q "^bind=127.0.0.1:$RESTACT_TEST_PORT" "$tmp/good.log" && ok "smoke binds RESTACT_TEST_PORT" || bad "RESTACT_BIND not 127.0.0.1:$RESTACT_TEST_PORT: $(grep '^bind=' "$tmp/good.log" | sort -u | tr '\n' ' ')"
  bad_cwd="$(grep '^cwd=' "$tmp/good.log" | grep -E "restact(/|$)|restactd-v0.1.0|/good" || true)"
  [ -z "$bad_cwd" ] && ok "stub runs from an unrelated cwd" || bad "stub ran from the repo or the prefix: $bad_cwd"
else bad "stub log absent: smoke never executed bin/restactd"; fi

# flavour/feature mismatch is caught by --version alone
t2="$(mk wrongfeat 0.1.0 openbao,otel,postgres)"
c="$(rc "$t2" --flavour slim)"; [ "$c" != 0 ] && ok "slim tarball reporting full features fails" || bad "feature mismatch must fail"
grep -q '^FAIL - features=' "$tmp/out" && ok "the failure is the features check" || bad "no 'FAIL - features=' line: $(tail -3 "$tmp/out")"
t3="$(mk wrongver 0.1.0 none 9.9.9)"
c="$(rc "$t3" --flavour slim)"; [ "$c" != 0 ] && ok "a version token that differs from the tarball name fails" || bad "version mismatch must fail"
grep -q '^FAIL - version token' "$tmp/out" && ok "the failure is the version-token check" || bad "no 'FAIL - version token' line: $(tail -3 "$tmp/out")"
grep -q '^FAIL - commit=' "$tmp/out" && bad "the version row also failed the commit check" || ok "the version row passes the commit check"
t4="$(mk badcommit 0.1.0 none 0.1.0 NOTHEX1)"
c="$(rc "$t4" --flavour slim)"; [ "$c" != 0 ] && ok "a non-hex commit= on a release version fails" || bad "bad commit must fail"
grep -q "^FAIL - commit='NOTHEX1' is not 7 lowercase hex" "$tmp/out" && ok "the failure is the commit-format check" || bad "no commit-format FAIL line: $(tail -3 "$tmp/out")"
c="$(rc "$t" --flavour slim --commit 1234567)"; [ "$c" != 0 ] && ok "--commit that differs from commit= fails" || bad "--commit mismatch must fail"
grep -q '^FAIL - commit=.*differs from the expected 1234567' "$tmp/out" && ok "the failure is the --commit equality check" || bad "no --commit FAIL line"
t5="$(mk shortcommit 0.1.0 none 0.1.0 abc123abc123)"
c="$(rc "$t5" --flavour slim)"; [ "$c" != 0 ] && grep -q '^FAIL - commit=' "$tmp/out" && ok "a 12-hex commit= fails the 7-hex rule" || bad "12-hex commit must fail"
# the good stub passes every --version check (only the unbootable host fails)
rc "$t" --flavour slim >/dev/null; grep -q '^FAIL - \(commit\|version\|features\|runner\|js-\|py-\)' "$tmp/out" && bad "the good stub fails a --version check: $(grep '^FAIL' "$tmp/out" | head -3)" || ok "the good stub passes every --version check"

# a nightly tarball is <X.Y.Z>-nightly.<D>[.N] but its binary is stamped with the crate version X.Y.Z
tn="$(mk nightly 0.1.0-nightly.20261112 none 0.1.0)"
c="$(rc "$tn" --flavour slim)"
grep -q '^ok   - version token is 0.1.0$' "$tmp/out" && ok "a nightly tarball expects the version token 0.1.0 (the crate version)" || bad "a nightly tarball must expect the version token 0.1.0: $(grep -i 'version token' "$tmp/out" | head -2)"
grep -q '^FAIL - version token' "$tmp/out" && bad "a nightly tarball whose binary reports 0.1.0 fails the version-token check" || ok "a nightly tarball whose binary reports the crate version passes the version-token check"
grep -q "^ok   - commit=abc123f is 7 lowercase hex" "$tmp/out" && ok "a nightly keeps the 7-hex commit format check (no -dev exemption)" || bad "a nightly must run the commit format check: $(grep -i 'commit' "$tmp/out" | head -2)"
tn2="$(mk nightly2 0.1.0-nightly.20261112.2 none 0.1.0)"
c="$(rc "$tn2" --flavour slim)"
grep -q '^ok   - version token is 0.1.0$' "$tmp/out" && ok "a numbered nightly tarball also expects the crate version token" || bad "a numbered nightly tarball must expect the version token 0.1.0: $(grep -i 'version token' "$tmp/out" | head -2)"
tn3="$(mk nightlyfull 0.1.0-nightly.20261112 none 0.1.0-nightly.20261112)"
c="$(rc "$tn3" --flavour slim)"
grep -q '^FAIL - version token' "$tmp/out" && ok "a nightly binary that reports the whole nightly string fails the version-token check" || bad "a nightly binary reporting 0.1.0-nightly.20261112 must fail the version-token check"
tn4="$(mk nightlybase 0.1.0-nightly.20261112 none 0.2.0)"
c="$(rc "$tn4" --flavour slim)"
grep -q '^FAIL - version token' "$tmp/out" && ok "a nightly binary reporting another base version fails the version-token check" || bad "a nightly binary reporting 0.2.0 must fail the version-token check"
tn5="$(mk nightlycommit 0.1.0-nightly.20261112 none 0.1.0 NOTHEX1)"
c="$(rc "$tn5" --flavour slim)"
grep -q "^FAIL - commit='NOTHEX1' is not 7 lowercase hex" "$tmp/out" && ok "a nightly with a non-hex commit= fails the commit-format check" || bad "a nightly with a non-hex commit= must fail the commit-format check: $(grep -i 'commit' "$tmp/out" | head -2)"
tn6="$(mk nightlydev 0.1.0-nightly.20261112 none dev)"
c="$(rc "$tn6" --flavour slim)"
grep -q '^FAIL - version token' "$tmp/out" && ok "a nightly binary reporting dev fails the version-token check (only *-dev tarballs report dev)" || bad "a nightly binary reporting dev must fail the version-token check"
# Only the exact nightly shape (D = 8 digits, N >= 1 without a leading zero) has the crate-version token; anything else expects the full version.
for badn in 0.0.0-nightly.garbage 0.0.0-nightly.2026111 0.0.0-nightly.20261112.0 0.0.0-nightly.20261112.01 0.0.0-nightly.20261112x 0.0-nightly.20261112; do
  tg="$(mk "bad$badn" "$badn" none 0.0.0)"
  c="$(rc "$tg" --flavour slim)"
  grep -q '^FAIL - version token' "$tmp/out" && ok "[$badn] is not a nightly: a binary printing 0.0.0 fails the version token" || bad "[$badn] must not be treated as a nightly (the token must equal the full version): $(grep -i 'version token' "$tmp/out" | head -2)"
done
# A nightly of a release candidate is <X.Y.Z-rc.N>.nightly.<D>[.N], and its binary is stamped X.Y.Z-rc.N.
for rn in 0.1.0-rc.1.nightly.20261112 0.1.0-rc.1.nightly.20261112.2; do
  c="$(rc "$(mk "rc$rn" "$rn" none 0.1.0-rc.1)" --flavour slim)"
  grep -q '^ok   - version token is 0\.1\.0-rc\.1$' "$tmp/out" && ok "[$rn] expects the version token 0.1.0-rc.1" || bad "[$rn] must expect the version token 0.1.0-rc.1: $(grep -i 'version token' "$tmp/out" | head -2)"
done
for rep in 0.1.0 0.1.0-rc.1.nightly.20261112; do
  c="$(rc "$(mk "rcrep$rep" 0.1.0-rc.1.nightly.20261112 none "$rep")" --flavour slim)"
  grep -q '^FAIL - version token.*(want 0\.1\.0-rc\.1)$' "$tmp/out" && ok "an rc nightly binary reporting $rep fails, wanting 0.1.0-rc.1" || bad "an rc nightly binary reporting $rep must fail, wanting 0.1.0-rc.1: $(grep -i 'version token' "$tmp/out" | head -2)"
done
# Malformed rc nightlies expect the whole version: the binary reports what a loose match would strip it to.
for badn in 0.0.0-rc.1.nightly.garbage 0.0.0-rc.1.nightly.2026111 0.0.0-rc.1.nightly.20261112.0 0.0.0-rc.1.nightly.20261112.01 0.0.0-rc.01.nightly.20261112 \
            0.0.0-rc.nightly.20261112 0.0.0-rc.1.2.nightly.20261112 0.0.0-beta.1.nightly.20261112 0.0.0-rc.1-nightly.20261112; do
  rep="${badn%%.nightly.*}"; rep="${rep%-nightly.*}"
  c="$(rc "$(mk "badrc$badn" "$badn" none "$rep")" --flavour slim)"
  grep -q '^FAIL - version token' "$tmp/out" && ok "[$badn] is not a nightly: a binary printing $rep fails the version token" || bad "[$badn] must not be treated as a nightly: $(grep -i 'version token' "$tmp/out" | head -2)"
done
# the existing shapes keep their token: a final version is itself, a -dev version reports dev
td="$(mk devtar 0.1.0-dev none dev abc123f)"
c="$(rc "$td" --flavour slim)"
grep -q '^ok   - version token is dev$' "$tmp/out" && ok "a -dev tarball still expects the version token dev" || bad "a -dev tarball must still expect dev: $(grep -i 'version token' "$tmp/out" | head -2)"

# portability: no sha256sum on PATH (macOS) must not turn the run into a tool-missing crash (127) or message
nb="$tmp/nobin"; mkdir -p "$nb"
for d in /usr/bin /bin; do for f in "$d"/*; do b="${f##*/}"; [ "$b" = sha256sum ] || [ -e "$nb/$b" ] || ln -s "$f" "$nb/$b" 2>/dev/null || true; done; done
c="$( ( cd "$tmp" && PATH="$nb" /usr/bin/env bash "$SMOKE" "$t" --flavour slim >"$tmp/out2" 2>&1 ); echo $? )"
[ "$c" = 1 ] && ok "without sha256sum on PATH the smoke still fails cleanly (exit 1)" || bad "no-sha256sum run exited $c"
grep -qi 'sha256sum.*not found' "$tmp/out2" && bad "smoke depends on sha256sum" || ok "no 'sha256sum: not found' in the output"

# build-target.sh runs `bash scripts/release/smoke.sh` from the repo root, so $0 is relative; once smoke.sh has
# changed directory, `dirname "$0"` no longer resolves. Every $0 lookup must come before the first top-level cd.
first_cd="$(grep -n '^cd ' "$SMOKE" | head -1 | cut -d: -f1)"
late0="$(awk -v n="${first_cd:-0}" 'NR>n && /dirname "\$0"/ {print NR}' "$SMOKE")"
[ -n "$first_cd" ] && [ -z "$late0" ] && ok "smoke.sh resolves its own path before its first cd" || bad "smoke.sh reads \$0 after its first cd (line ${late0:-?}); a relative \$0 then breaks"

# The conformance leg's RESTACT_WORKER_CONFINEMENT (needs a host that serves /healthz): a stub restactd records the
# isolation and confinement variables of every boot, a stub conformance tarball passes, and a uname shim stands in for macOS.
# Boot order: installed, tampered runner, database url, in-process conformance, process-isolation conformance.
sv="$tmp/serve"; stop="restactd-v0.1.0-x86_64-unknown-linux-gnu"; ctop="restact-conformance-v0.1.0-x86_64-unknown-linux-gnu"
mkdir -p "$sv/$stop/bin" "$sv/$stop/share/restactd/runners" "$sv/$ctop/bin" "$tmp/shim"
printf 'js\n' >"$sv/$stop/share/restactd/runners/js_runner.wasm"; printf 'py\n' >"$sv/$stop/share/restactd/runners/py_runner.wasm"
jsh="$(python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$sv/$stop/share/restactd/runners/js_runner.wasm")"
pyh="$(python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$sv/$stop/share/restactd/runners/py_runner.wasm")"
cat >"$sv/$stop/bin/restactd" <<S
#!/usr/bin/env python3
import os, sys, http.server, socketserver
if len(sys.argv) > 1 and sys.argv[1] == "--version":
    print("restactd 0.1.0 commit=abc123f target=x86_64-unknown-linux-gnu profile=release features=none js-runner=$jsh py-runner=$pyh"); sys.exit(0)
e = os.environ
if len(sys.argv) > 2 and sys.argv[1:3] == ["token", "mint"]:
    with open("$tmp/serve.jwt", "a") as f:
        f.write("mint secret=%s\n" % ("set" if e.get("RESTACT_JWT_SECRET") else "unset"))
    print("fake.token." + sys.argv[sys.argv.index("--sub") + 1]); sys.exit(0)
if e.get("RESTACT_JWT_SECRET"):
    with open("$tmp/serve.jwt", "a") as f:
        f.write("boot secret=set\n")
with open("$tmp/serve.boots", "a") as f:
    f.write("iso=%s conf=%s\n" % (e.get("RESTACT_ISOLATION", "-"), e.get("RESTACT_WORKER_CONFINEMENT", "-")))
if e.get("RESTACT_DATABASE_URL"):
    sys.stderr.write("use restactd-full\n"); sys.exit(1)
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200); self.end_headers(); self.wfile.write(b"ok")
    def log_message(self, *a): pass
host, port = e["RESTACT_BIND"].split(":")
socketserver.TCPServer.allow_reuse_address = True
with socketserver.TCPServer((host, int(port)), H) as srv: srv.serve_forever()
S
chmod 0755 "$sv/$stop/bin/restactd"
printf '#!/bin/sh\nexit 0\n' >"$sv/$ctop/bin/restact-conformance"; chmod 0755 "$sv/$ctop/bin/restact-conformance"
tar -czf "$tmp/serve.tar.gz" -C "$sv" "$stop"; tar -czf "$tmp/serve-conf.tar.gz" -C "$sv" "$ctop"
printf '#!/bin/sh\n[ "$1" = "-s" ] && { echo Darwin; exit 0; }\nexec /usr/bin/uname "$@"\n' >"$tmp/shim/uname"; chmod 0755 "$tmp/shim/uname"
# iso_row LABEL WANT [PATH-PREFIX] [VAR=value ...]: run the smoke, then check the five boots.
iso_row() {
  local label="$1" want="$2" pfx="$3"; shift 3
  rm -f "$tmp/serve.boots"
  ( cd "$tmp" && limited "$tmp/out-iso" env -u RESTACT_WORKER_CONFINEMENT ${pfx:+PATH="$pfx:$PATH"} "$@" bash "$SMOKE" "$tmp/serve.tar.gz" --flavour slim --commit abc123f "$tmp/serve-conf.tar.gz" ) || true
  local n pre iso
  n="$(wc -l <"$tmp/serve.boots" 2>/dev/null | tr -d ' ')"; pre="$(head -4 "$tmp/serve.boots" 2>/dev/null | grep -vc '^iso=- conf=-$' || true)"
  iso="$(sed -n 5p "$tmp/serve.boots" 2>/dev/null)"
  [ "$n" = 5 ] && ok "$label: the stub saw all five boots" || bad "$label: the stub saw $n boots, want 5: $(tail -3 "$tmp/out-iso")"
  [ "$pre" = 0 ] && ok "$label: the first four boots carry neither variable" || bad "$label: an earlier boot got isolation or confinement: $(head -4 "$tmp/serve.boots" | tr '\n' ' ')"
  [ "$iso" = "iso=process conf=$want" ] && ok "$label: the process-isolation boot has conf=$want" || bad "$label: process-isolation boot is '$iso', want conf=$want"
}
iso_row "linux, nothing set" - ""
iso_row "darwin shim" off "$tmp/shim"
iso_row "linux, explicit best-effort" best-effort "" RESTACT_WORKER_CONFINEMENT=best-effort
iso_row "darwin shim, explicit required" required "$tmp/shim" RESTACT_WORKER_CONFINEMENT=required
iso_row "darwin shim, explicit empty" off "$tmp/shim" RESTACT_WORKER_CONFINEMENT=

serve_t="$tmp/serve.tar.gz"

# --client: the restact archive. A missing file and an archive of another version are usage errors; with a stub
# restact the smoke must drive every published command (the log is the intercept) from the neutral cwd, aimed at its own port.
[ "$(rc "$t" --flavour slim --client "$tmp/missing-client.tar.gz")" = 2 ] && ok "a missing --client tarball exits 2" || bad "a missing --client tarball must exit 2"
[ "$(rc "$t" --flavour slim --client)" = 2 ] && ok "--client without a value exits 2" || bad "--client without a value must exit 2"
mkclient() { # name version [reported version] -> tarball path; a restact stub that logs argv, cwd, RESTACT_URL and RESTACT_MCP_HOST_URL
  local n="$1" rep="${3:-$2}" top="restact-v$2-x86_64-unknown-linux-gnu"
  mkdir -p "$tmp/$n/$top/bin"
  cat >"$tmp/$n/$top/bin/restact" <<S
#!/bin/sh
{ echo "argv=\$*"; echo "cwd=\$PWD"; echo "url=\${RESTACT_URL:-}"; echo "mcpurl=\${RESTACT_MCP_HOST_URL:-}"; } >>"$tmp/$n.log"
case "\$1" in --version) echo "restact $rep commit=abc123f target=x86_64-unknown-linux-gnu profile=release features=cli,mcp"; exit 0 ;; esac
echo "stub: no host" >&2; exit 1
S
  chmod 0755 "$tmp/$n/$top/bin/restact"
  tar -czf "$tmp/$n.tar.gz" -C "$tmp/$n" "$top"; echo "$tmp/$n.tar.gz"
}
tcw="$(mkclient wrongclient 9.9.9)"
[ "$(rc "$t" --flavour slim --client "$tcw")" = 2 ] && ok "a restact archive of another version exits 2" || bad "a restact archive of another version must exit 2"
tcl="$(mkclient goodclient 0.1.0)"
rm -f "$tmp/serve.jwt"
rc "$serve_t" --flavour slim --commit abc123f --client "$tcl" >/dev/null
# The caller walkthrough boots one authenticated host and mints both tokens from the archive's restactd under the same secret;
# every other boot stays unauthenticated. The log is a separate file so the iso_row boot rows keep matching exactly.
[ "$(grep -c '^boot secret=set$' "$tmp/serve.jwt" 2>/dev/null || true)" = 1 ] && ok "exactly one client boot carries RESTACT_JWT_SECRET" || bad "want one boot with RESTACT_JWT_SECRET: $(tr '\n' ' ' <"$tmp/serve.jwt" 2>/dev/null)"
[ "$(grep -c '^mint secret=set$' "$tmp/serve.jwt" 2>/dev/null || true)" = 2 ] && [ "$(grep -c '^mint secret=unset$' "$tmp/serve.jwt" 2>/dev/null || true)" = 0 ] \
  && ok "restactd token mint ran twice, each with the secret" || bad "want two token mints under RESTACT_JWT_SECRET: $(tr '\n' ' ' <"$tmp/serve.jwt" 2>/dev/null)"
for want in 'argv=--version' 'argv=deploy hello.js --verb greeter:hello --kind function' 'argv=call greeter:hello --query input=Ada' \
            "argv=deploy visit.js --verb pages/{id}:visit --kind action" 'argv=call pages/home:visit' 'argv=get pages/home' \
            'argv=discover' 'argv=discover --raw' 'argv=call greeter:spin' 'argv=ls objects' 'argv=deploy bump.js --verb counters/{id}:bump --kind action' 'argv=mcp' 'argv=get counters/a' \
            'argv=deploy summary.js --verb library:summary --kind function --exec public --deny compose --deny event' 'argv=call library:summary' \
            'argv=get library/book/2' 'argv=ls objects --prefix library/book/' 'argv=put library/book/3 --content-type application/json' 'argv=get library:summary/meta'; do
  grep -qxF -- "$want" "$tmp/goodclient.log" 2>/dev/null && ok "the smoke ran restact: $want" || bad "the smoke never ran restact: $want"
done
grep -qxF "url=http://127.0.0.1:$RESTACT_TEST_PORT" "$tmp/goodclient.log" 2>/dev/null && ok "restact is aimed at the smoke's host through RESTACT_URL" || bad "RESTACT_URL is not http://127.0.0.1:$RESTACT_TEST_PORT: $(grep '^url=' "$tmp/goodclient.log" 2>/dev/null | sort -u | tr '\n' ' ')"
grep -qxF "mcpurl=http://127.0.0.1:$RESTACT_TEST_PORT" "$tmp/goodclient.log" 2>/dev/null && ok "the bridge is aimed at the smoke's host through RESTACT_MCP_HOST_URL" || bad "RESTACT_MCP_HOST_URL is not http://127.0.0.1:$RESTACT_TEST_PORT"
bad_ccwd="$(grep '^cwd=' "$tmp/goodclient.log" 2>/dev/null | grep -E "restact(/|$)|restact-v0.1.0|restactd-v0.1.0|/goodclient|/serve" || true)"
[ -z "$bad_ccwd" ] && ok "restact runs from an unrelated cwd" || bad "restact ran from the repo or a prefix: $bad_ccwd"
grep -q '^FAIL - restact call greeter:hello prints Hello, Ada!' "$tmp/out" && ok "the failure names the restact call cell" || bad "no 'FAIL - restact call greeter:hello' line: $(grep '^FAIL' "$tmp/out" | head -3)"
tcb="$(mkclient badtokenclient 0.1.0 9.9.9)"
rc "$serve_t" --flavour slim --commit abc123f --client "$tcb" >/dev/null
grep -q '^FAIL - restact --version token' "$tmp/out" && ok "a restact that reports another version token fails the --version cell" || bad "no 'FAIL - restact --version token' line: $(grep '^FAIL' "$tmp/out" | head -3)"
rc "$serve_t" --flavour slim --commit abc123f >/dev/null
grep -Eq '^(ok  |FAIL) +- restact ' "$tmp/out" && bad "a run without --client mentions restact: $(grep -E "^(ok  |FAIL) +- restact " "$tmp/out" | head -2)" || ok "a run without --client skips every client cell"
tcv="$(mkclient devclient 0.1.0-dev)"
[ "$(rc "$serve_t" --flavour slim --client "$tcv")" = 2 ] && ok "a -dev restact archive beside a 0.1.0 restactd exits 2" || bad "mismatched client and server versions must exit 2"

# The walkthrough page and the smoke run the same function, seed bodies and commands and print the same lines; a drift in
# either is a red row here. drift PAGE [SMOKE]: 0 when PAGE's summary.js equals SMOKE's, and every seed body, answer, printed
# line (restact errors, deployed, ls rows, /policy) and command on PAGE is also in SMOKE (default: smoke.sh).
drift() {
  python3 -I - "$1" "${2:-$SMOKE}" <<'PY'
import re, sys
page, smoke = (open(a).read() for a in sys.argv[1:3])
smoke = smoke.replace("\\$", "$")
a = re.search(r"cat > summary\.js <<'EOF'\n(.*?)\nEOF\n", page, re.S)
b = re.search(r"summary\.js\" <<'JS'\n(.*?)\nJS\n", smoke, re.S)
if not a or not b or a.group(1) != b.group(1):
    sys.exit(1)
answers = set(re.findall(r'^\{"books":.*\}$', page, re.M))
bodies = re.findall(r"^echo '(.*)' \| RESTACT_TOKEN=\$\w+ restact put ", page, re.M)
cmds = re.findall(r"^(?:RESTACT_TOKEN=\$\w+ )?(restact (?:deploy|call|get|ls) [^|\n]*)$", page, re.M)
outs = re.findall(r"^(restact: .*|deployed .*|library/book/\d+  \d+|\{\"execute\".*)$", page, re.M)
need = list(answers) + ["'%s'" % x for x in bodies] + outs
missing = [x for x in need if x not in smoke] + [c for c in cmds if not re.search(re.escape(c) + r"(?:\)| 2>&1)", smoke)]
sys.exit(0 if answers and bodies and not missing else 1)
PY
}
page="$here/../../docs/guides/caller-walkthrough.md"
if [ -f "$page" ]; then
  drift "$page" && ok "the walkthrough's summary.js and answers match the smoke's" || bad "docs/guides/caller-walkthrough.md and smoke.sh disagree on summary.js, a seed body, a command or an expected line"
  sed 's/page.objects.map/page.objects.filter(Boolean).map/' "$page" >"$tmp/page-js-drift.md"
  drift "$tmp/page-js-drift.md" && bad "a changed summary.js on the page is not caught" || ok "a changed summary.js on the page is caught"
  sed 's/"pages":667/"pages":666/' "$page" >"$tmp/page-answer-drift.md"
  drift "$tmp/page-answer-drift.md" && bad "a changed expected answer on the page is not caught" || ok "a changed expected answer on the page is caught"
  # each perturbation is a one-line edit of a copy, on the page side and on the smoke side
  pd() { sed "$1" "$page" >"$tmp/page-drift.md"; drift "$tmp/page-drift.md" && bad "page drift not caught: $2" || ok "page drift caught: $2"; }
  sd() { sed "$1" "$SMOKE" >"$tmp/smoke-drift.sh"; drift "$page" "$tmp/smoke-drift.sh" && bad "smoke drift not caught: $2" || ok "smoke drift caught: $2"; }
  pd 's/"pages":"412"/"pages":"413"/' "a seed body"
  pd 's/ --deny event//' "the deploy flags"
  pd 's/no object data at/no data at/' "the 404 line"
  pd 's/requires its owner$/requires an owner/' "the 403 line"
  pd 's/^library\/book\/9  4$/library\/book\/9  5/' "an ls row"
  pd 's/"read":"owner","write"/"read":"public","write"/' "the policy output"
  pd 's/restact get library:summary\/policy/restact get library:summary\/policyx/' "a command"
  sd 's/Number(r.properties.pages)/Number(r.properties.pagez)/' "summary.js"
  sd 's/no object data at/no data at/' "the 404 line"
  sd 's/"pages":"412"/"pages":"413"/' "a seed body"
  sd 's/requires its owner"; chk/requires an owner"; chk/' "the 403 line"
  sd 's/library:summary\/policy)/library:summary\/policyx)/' "the /policy command"
else bad "docs/guides/caller-walkthrough.md exists"; fi

[ "$fail" = 0 ] && echo "smoke-test: PASS" || { echo "smoke-test: FAIL"; exit 1; }
