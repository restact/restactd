#!/usr/bin/env bash
# Tests for scripts/release/verify-pins.sh (restact#485 PR-3 review I4): the plugin pins updater parses the
# release's checksums.txt, and each pinned hash equals the restact tarball's own. The workflow's verify job and
# release-local.sh run this one script. Needs all three targets, so a private or single-target run skips it.
#   verify-pins.sh ASSETS_DIR VERSION      exit 0 ok, 1 a mismatch or a parse failure, 2 usage
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/verify-pins-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }
if [ ! -x "$HERE/verify-pins.sh" ]; then
  bad "scripts/release/verify-pins.sh exists and is executable"; printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi
V=1.2.3
mk() { # mk DIR : an assets dir with the three restact tarballs and a matching checksums.txt
  local d="$1" t
  mkdir -p "$d"
  for t in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin; do echo "restact-$t" > "$d/restact-v$V-$t.tar.gz"; done
  (cd "$d" && sha256sum -- *.tar.gz > checksums.txt)
}
A="$TMP/a"; mk "$A"
"$HERE/verify-pins.sh" "$A" "$V" >/dev/null 2>"$TMP/err"; rc=$?
[ "$rc" -eq 0 ] && ok "matching checksums.txt and tarballs pass" || bad "matching checksums.txt and tarballs pass" "rc=$rc $(cat "$TMP/err")"
B="$TMP/b"; mk "$B"; echo tampered > "$B/restact-v$V-aarch64-apple-darwin.tar.gz"
"$HERE/verify-pins.sh" "$B" "$V" >/dev/null 2>"$TMP/err"; rc=$?
[ "$rc" -eq 1 ] && ok "a tarball that does not match its pinned hash fails" || bad "a tarball that does not match its pinned hash fails" "rc=$rc"
C="$TMP/c"; mk "$C"; grep -v aarch64-apple-darwin "$C/checksums.txt" > "$C/x" && mv "$C/x" "$C/checksums.txt"
"$HERE/verify-pins.sh" "$C" "$V" >/dev/null 2>"$TMP/err"; rc=$?
[ "$rc" -eq 1 ] && ok "a checksums.txt missing a target fails" || bad "a checksums.txt missing a target fails" "rc=$rc"
"$HERE/verify-pins.sh" >/dev/null 2>&1; rc=$?
[ "$rc" -eq 2 ] && ok "no arguments is a usage error" || bad "no arguments is a usage error" "rc=$rc"
printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
