#!/usr/bin/env bash
# T6 contract test for scripts/release/smoke.sh (red until it exists): argument handling and failure
# propagation against a fake extracted-tarball whose bin/restactd is a stub. The real smoke against a
# real build is the implementer's local R1 gate. Contract:
#   smoke.sh <restactd tarball> --flavour slim|full [<conformance tarball>]
#   exit 2 on a usage error (no args, unknown flavour, missing tarball); non-zero on any failed check;
#   extracts to a temp prefix, runs bin/restactd from a cwd that is neither the repo nor the prefix, with
#   Portable to macOS: no GNU-only flags, no hard sha256sum dependency (shasum -a 256 fallback).
#   RESTACT_BIND=127.0.0.1:$RESTACT_TEST_PORT, and checks `--version` (version token, features=none|openbao,otel,postgres).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
SMOKE="$here/smoke.sh"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
fail=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; fail=1; }

if [ ! -f "$SMOKE" ]; then bad "scripts/release/smoke.sh exists"; echo "smoke-test: FAIL"; exit 1; fi
export RESTACT_TEST_PORT=9351

mk() { # name version features -> tarball path; stub logs cwd + RESTACT_BIND + argv, then fails to boot
  local n="$1" ver="$2" feat="$3" top="restactd-v$2-x86_64-unknown-linux-gnu"
  mkdir -p "$tmp/$n/$top/bin" "$tmp/$n/$top/share/restactd/runners"
  cat >"$tmp/$n/$top/bin/restactd" <<S
#!/bin/sh
{ echo "argv=\$*"; echo "cwd=\$PWD"; echo "bind=\${RESTACT_BIND:-}"; } >>"$tmp/$n.log"
case "\$1" in --version) echo "restactd $ver commit=abc123abc123 target=x86_64-unknown-linux-gnu profile=release features=$feat"; exit 0 ;; esac
echo "stub: refusing to boot" >&2; exit 1
S
  chmod 0755 "$tmp/$n/$top/bin/restactd"; printf 'js\n' >"$tmp/$n/$top/share/restactd/runners/js_runner.wasm"
  tar -czf "$tmp/$n.tar.gz" -C "$tmp/$n" "$top"; echo "$tmp/$n.tar.gz"
}
rc() { ( cd "$tmp" && timeout 120 bash "$SMOKE" "$@" >"$tmp/out" 2>&1 ); echo $?; }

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
grep -qi 'features' "$tmp/out" && ok "the failure names features" || bad "failure output does not mention features: $(tail -3 "$tmp/out")"
t3="$(mk wrongver 9.9.9 none)"
c="$(rc "$t3" --flavour slim)"; [ "$c" != 0 ] && ok "a version token that differs from the tarball name fails" || bad "version mismatch must fail"
grep -qi 'version' "$tmp/out" && ok "the failure names the version" || bad "failure output does not mention version"

# portability: no sha256sum on PATH (macOS) must not turn the run into a tool-missing crash (127) or message
nb="$tmp/nobin"; mkdir -p "$nb"
for d in /usr/bin /bin; do for f in "$d"/*; do b="${f##*/}"; [ "$b" = sha256sum ] || [ -e "$nb/$b" ] || ln -s "$f" "$nb/$b" 2>/dev/null || true; done; done
c="$( ( cd "$tmp" && PATH="$nb" timeout 120 /usr/bin/env bash "$SMOKE" "$t" --flavour slim >"$tmp/out2" 2>&1 ); echo $? )"
[ "$c" = 1 ] && ok "without sha256sum on PATH the smoke still fails cleanly (exit 1)" || bad "no-sha256sum run exited $c"
grep -qi 'sha256sum.*not found' "$tmp/out2" && bad "smoke depends on sha256sum" || ok "no 'sha256sum: not found' in the output"

[ "$fail" = 0 ] && echo "smoke-test: PASS" || { echo "smoke-test: FAIL"; exit 1; }
