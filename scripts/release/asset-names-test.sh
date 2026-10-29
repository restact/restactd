#!/usr/bin/env bash
# Tests for scripts/release/asset-names.sh (restact#485 T11, r2 finding 6).
#
#   asset-names.sh ASSETS_DIR
#   ASSETS_DIR holds checksums.txt (sha256sum format) and the files it lists. Succeeds only when
#     - `sha256sum -c checksums.txt` passes, AND
#     - the directory holds exactly the listed files plus checksums.txt (no extra file, no subdirectory,
#       no symlink, no listed name that is a path).
#   Then prints the listed names, one per line, on stdout: what publish uploads, never a glob.
#   Failure: exit 1, `asset-names: <reason>` on stderr naming the offender, nothing on stdout.
#   Usage error: exit 2.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/asset-names-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }
S="$HERE/asset-names.sh"
if [ ! -x "$S" ]; then
  bad "scripts/release/asset-names.sh exists and is executable"
  printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi

mk() { rm -rf "$1"; mkdir -p "$1"; for n in a-v1.tar.gz b-v1.tar.gz c-v1.tar.gz; do printf 'x %s\n' "$n" > "$1/$n"; done; (cd "$1" && sha256sum a-v1.tar.gz b-v1.tar.gz c-v1.tar.gz > checksums.txt); }
run() { OUT="$("$S" "$@" 2>"$TMP/err")"; RC=$?; ERR="$(cat "$TMP/err")"; }
refused() { # refused DESC DIR WORD
  run "$2"
  if [ "$RC" -eq 1 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -q 'asset-names:' && printf '%s' "$ERR" | grep -q -- "$3"; then ok "$1"; else bad "$1" "rc=$RC out=[$OUT] err=[$ERR] (want /$3/)"; fi
}

mk "$TMP/g"; run "$TMP/g"
[ "$RC" -eq 0 ] && [ "$OUT" = "$(printf 'a-v1.tar.gz\nb-v1.tar.gz\nc-v1.tar.gz')" ] && ok "a consistent directory prints the listed names" || bad "a consistent directory prints the listed names" "rc=$RC out=[$OUT] err=[$ERR]"
case "$OUT" in *checksums.txt*) bad "checksums.txt is not in the printed names (publish adds it itself)" ;; *) ok "checksums.txt is not in the printed names (publish adds it itself)" ;; esac
mk "$TMP/x"; echo stray > "$TMP/x/notes.md"; refused "an extra file the checksums do not list is refused" "$TMP/x" notes.md
mk "$TMP/d"; mkdir "$TMP/d/sub"; refused "a subdirectory is refused" "$TMP/d" sub
mk "$TMP/l"; ln -s a-v1.tar.gz "$TMP/l/link.tar.gz"; refused "a symlink is refused" "$TMP/l" link.tar.gz
mk "$TMP/t"; echo tampered > "$TMP/t/b-v1.tar.gz"; refused "a file that fails sha256sum -c is refused" "$TMP/t" b-v1.tar.gz
mk "$TMP/m"; rm "$TMP/m/c-v1.tar.gz"; refused "a listed file that is missing is refused" "$TMP/m" c-v1.tar.gz
mk "$TMP/n"; rm "$TMP/n/checksums.txt"; refused "a missing checksums.txt is refused" "$TMP/n" checksums.txt
mk "$TMP/p"; sed -i 's#  a-v1#  ../a-v1#' "$TMP/p/checksums.txt"; refused "a listed name that is a path is refused" "$TMP/p" '\.\./'
mk "$TMP/h"; printf '.hidden\n' > "$TMP/h/.hidden"; refused "a hidden extra file is refused" "$TMP/h" hidden
mk "$TMP/b"; sed -i 's/^[0-9a-f]\{64\}  b-v1/b-v1/' "$TMP/b/checksums.txt"
run "$TMP/b"; [ "$RC" -ne 0 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -q 'asset-names:' && ok "a checksums line with no hash is refused, nothing printed" || bad "a checksums line with no hash is refused, nothing printed" "rc=$RC out=[$OUT] err=[$ERR]"
mk "$TMP/b2"; printf 'b-v1.tar.gz\n' > "$TMP/b2/checksums.txt"; sed -n 1p "$TMP/g/checksums.txt" >> "$TMP/b2/checksums.txt"
run "$TMP/b2"; [ "$RC" -ne 0 ] && [ -z "$OUT" ] && ok "a bare name next to a valid line is refused" || bad "a bare name next to a valid line is refused" "rc=$RC out=[$OUT]"
mk "$TMP/b3"; printf 'not a checksum line\n' >> "$TMP/b3/checksums.txt"
run "$TMP/b3"; [ "$RC" -ne 0 ] && [ -z "$OUT" ] && ok "a line that is not hash-space-name is refused" || bad "a line that is not hash-space-name is refused" "rc=$RC out=[$OUT]"
run; [ "$RC" -eq 2 ] && ok "no argument: usage, exit 2" || bad "no argument: usage, exit 2" "rc=$RC"
run "$TMP/nonexistent"; [ "$RC" -eq 1 ] && ok "a missing directory is refused" || bad "a missing directory is refused" "rc=$RC"

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
