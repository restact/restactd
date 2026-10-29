#!/usr/bin/env bash
# Tests for scripts/release/pack-runners.sh (restact#485 T11, r2 finding 3): it must fail closed.
#   - a failing tar, a failing cp, a failing mkdir: non-zero exit, no tarball left behind;
#   - an empty input file, a missing one, a bad version: refused;
#   - the same input gives the same bytes (same sha), and the tarball unpacks to the three files.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/pack-runners-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }
S="$HERE/pack-runners.sh"
V=1.2.3
T="restactd-runners-v$V.tar.gz"

mksrc() { mkdir -p "$1"; printf 'js\n' > "$1/js_runner.wasm"; printf 'py\n' > "$1/py_runner.wasm"; printf 'h  js_runner.wasm\nh  py_runner.wasm\n' > "$1/SHA256SUMS"; }
run() { OUT_ERR="$("$@" 2>&1 >/dev/null)"; RC=$?; }
real() { command -v "$1"; }

mksrc "$TMP/src"
run env PATH="$PATH" "$S" "$TMP/src" "$TMP/out1" "$V"
[ "$RC" -eq 0 ] && [ -s "$TMP/out1/$T" ] && ok "a good input packs" || bad "a good input packs" "rc=$RC $OUT_ERR"
members="$(tar -tzf "$TMP/out1/$T" 2>/dev/null | sort | tr '\n' ' ')"
[ "$members" = "restactd-runners-v$V/ restactd-runners-v$V/SHA256SUMS restactd-runners-v$V/js_runner.wasm restactd-runners-v$V/py_runner.wasm " ] && ok "it unpacks to restactd-runners-v$V/ with the three files" || bad "it unpacks to the three files" "$members"
mksrc "$TMP/src2"; run "$S" "$TMP/src2" "$TMP/out2" "$V"
a="$(sha256sum < "$TMP/out1/$T")"; b="$(sha256sum < "$TMP/out2/$T" 2>/dev/null)"
[ -n "$b" ] && [ "$a" = "$b" ] && ok "the same input gives the same sha" || bad "the same input gives the same sha" "$a vs $b"

# The sha does not depend on the packer's umask (modes and ownership are normalised).
shas=""
for u in 022 002 077; do
  rm -rf "$TMP/srcu" "$TMP/ou-$u"
  ( umask "$u"; mksrc "$TMP/srcu"; "$S" "$TMP/srcu" "$TMP/ou-$u" "$V" >/dev/null 2>&1 )
  shas="$shas $(sha256sum < "$TMP/ou-$u/$T" 2>/dev/null | cut -d' ' -f1)"
done
set -- $shas
[ $# -eq 3 ] && [ -n "$1" ] && [ "$1" = "$2" ] && [ "$2" = "$3" ] && ok "umask 022, 002 and 077 give one sha" || bad "umask 022, 002 and 077 give one sha" "$shas"
modes="$(tar -tvzf "$TMP/ou-077/$T" 2>/dev/null | awk '{print $1, $2}' | sort -u | tr '\n' ';')"
case "$modes" in *"-rw-r--r-- 0/0"*"drwxr-xr-x 0/0"*) ok "modes are normalised (dirs 755, files 644, owner 0/0)" ;; *) bad "modes are normalised" "$modes" ;; esac

# Fake tools that fail. The fake sits first on PATH; everything else is real.
fake() { # fake NAME BODY
  mkdir -p "$TMP/fake-$1"; printf '#!/usr/bin/env bash\n%s\n' "$2" > "$TMP/fake-$1/$1"; chmod +x "$TMP/fake-$1/$1"
}
fake tar 'echo "fake tar: boom" >&2; exit 2'
run env PATH="$TMP/fake-tar:$PATH" "$S" "$TMP/src" "$TMP/o-tar" "$V"
[ "$RC" -ne 0 ] && ok "a failing tar fails the script" || bad "a failing tar fails the script" "rc=$RC"
[ ! -s "$TMP/o-tar/$T" ] && ok "a failing tar leaves no tarball behind" || bad "a failing tar leaves no tarball behind" "$(ls -la "$TMP/o-tar")"

fake cp 'echo "fake cp: boom" >&2; exit 1'
run env PATH="$TMP/fake-cp:$PATH" "$S" "$TMP/src" "$TMP/o-cp" "$V"
[ "$RC" -ne 0 ] && ok "a failing cp fails the script" || bad "a failing cp fails the script" "rc=$RC"
[ ! -s "$TMP/o-cp/$T" ] && ok "a failing cp leaves no tarball behind" || bad "a failing cp leaves no tarball behind" "$(ls -la "$TMP/o-cp")"

fake gzip 'cat >/dev/null; echo "fake gzip: boom" >&2; exit 1'
run env PATH="$TMP/fake-gzip:$PATH" "$S" "$TMP/src" "$TMP/o-gz" "$V"
[ "$RC" -ne 0 ] && [ ! -s "$TMP/o-gz/$T" ] && ok "a failing gzip fails the script and leaves no tarball" || bad "a failing gzip fails the script" "rc=$RC"

mkdir -p "$TMP/blocked"; : > "$TMP/blocked/file"
run "$S" "$TMP/src" "$TMP/blocked/file/sub" "$V"
[ "$RC" -ne 0 ] && ok "an output directory that cannot be made fails" || bad "an output directory that cannot be made fails" "rc=$RC"

for f in js_runner.wasm py_runner.wasm SHA256SUMS; do
  mksrc "$TMP/e-$f"; : > "$TMP/e-$f/$f"
  run "$S" "$TMP/e-$f" "$TMP/oe-$f" "$V"
  if [ "$RC" -ne 0 ] && [ ! -e "$TMP/oe-$f/$T" ]; then ok "an empty $f is refused"; else bad "an empty $f is refused" "rc=$RC"; fi
  mksrc "$TMP/m-$f"; rm "$TMP/m-$f/$f"
  run "$S" "$TMP/m-$f" "$TMP/om-$f" "$V"
  if [ "$RC" -ne 0 ] && [ ! -e "$TMP/om-$f/$T" ]; then ok "a missing $f is refused"; else bad "a missing $f is refused" "rc=$RC"; fi
done
run "$S" "$TMP/src" "$TMP/ov" "v1.2.3"; [ "$RC" -ne 0 ] && ok "a v-prefixed version is refused" || bad "a v-prefixed version is refused" "rc=$RC"
run "$S" "$TMP/src" "$TMP/ov" ; [ "$RC" -eq 2 ] && ok "missing arguments: usage, exit 2" || bad "missing arguments: usage, exit 2" "rc=$RC"
grep -qE '^set -[a-z]*e[a-z]*o? *pipefail|^set -euo pipefail' "$S" && ok "the script sets -e and pipefail" || bad "the script sets -e and pipefail"

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
