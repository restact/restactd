#!/usr/bin/env bash
# Self-test of check-playground-bundle.sh: a clean bundle passes; a build directory, a stray file, a symlink, a nested example
# and a missing page each fail and name the path.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
g="$here/check-playground-bundle.sh"
t="$(mktemp -d "${TMPDIR:-/tmp}/check-playground-bundle-selftest.XXXXXX")"; trap 'rm -rf "$t"' EXIT
fail=0
bad() { echo "selftest: $1" >&2; fail=1; }
fixture() {
  rm -rf "${t:?}/examples"; mkdir -p "$t/examples/playground/examples"
  for f in index.html play.js style.css play.test.mjs README.md .gitignore examples/hello.js examples/hello.py; do : > "$t/examples/playground/$f"; done
}
run() { "$g" "$t" 2>"$t/err" >"$t/out"; echo $?; }
expect() { # WANT_RC LABEL NAME
  local rc; rc=$(run)
  [ "$rc" = "$1" ] || bad "$2: wanted exit $1, got $rc: $(cat "$t/err")"
  [ -z "${3:-}" ] || grep -q "$3" "$t/err" || bad "$2: stderr must name $3: $(cat "$t/err")"
}
fixture; expect 0 "a clean bundle"
fixture; mkdir -p "$t/examples/playground/target/debug"; : > "$t/examples/playground/target/debug/x.d"; expect 1 "a build directory" target/debug/x.d
fixture; : > "$t/examples/playground/notes.txt"; expect 1 "a stray file" notes.txt
fixture; ln -s /etc/hostname "$t/examples/playground/examples/leak.js"; expect 1 "a symlink" leak.js
fixture; mkdir -p "$t/examples/playground/examples/sub"; : > "$t/examples/playground/examples/sub/a.js"; expect 1 "a nested example" sub/a.js
fixture; rm "$t/examples/playground/index.html"; expect 2 "a missing page" index.html
rm -rf "${t:?}/examples"; expect 2 "no playground directory" playground
rc=$("$g" "$here/.." >/dev/null 2>"$t/err"; echo $?); [ "$rc" = 0 ] || bad "the real tree must pass, got $rc: $(cat "$t/err")"
[ "$fail" -eq 0 ] && echo "check-playground-bundle-selftest: ok"
exit "$fail"
