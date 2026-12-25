#!/usr/bin/env bash
# Tests for scripts/release/checksums.sh (restact#485 T11, r1 review finding 5 and 6).
#
# Contract pinned here:
#   checksums.sh ASSETS_DIR VERSION        VERSION is X.Y.Z[-pre], no leading v (the preflight output)
#   The EXACT expected asset set is derived from VERSION and the three targets, and checked BEFORE any
#   checksum is computed. For v<VERSION> that is 15 files:
#     restactd-v<V>-<T>.tar.gz  restactd-full-v<V>-<T>.tar.gz  restact-v<V>-<T>.tar.gz
#     restact-conformance-v<V>-<T>.tar.gz           for T in x86_64-unknown-linux-gnu,
#                                                   aarch64-unknown-linux-gnu, aarch64-apple-darwin
#     restactd-runners-v<V>.tar.gz                  (packed once, not per build leg)
#     restactd-docs-v<V>.tar.gz  restactd-docs-v<V>.tar.gz.sha256    (the built docs site, #901; the full
#                                                   set only, --x86-only does not expect them)
#   Success: writes ASSETS_DIR/checksums.txt (`sha256sum` format, bare names, C-locale byte order, not
#   listing itself), exit 0, nothing else on stdout. Failure (an extra file, a missing file, a
#   subdirectory, a malformed VERSION): exit 1, `checksums: <reason>` on stderr naming the offender,
#   and NO checksums.txt is written. Usage error: exit 2. A checksums.txt left by an earlier run is not
#   an "extra" and is replaced.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/checksums-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }

S="$HERE/checksums.sh"
if [ ! -x "$S" ]; then
  bad "scripts/release/checksums.sh exists and is executable"

printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi

TARGETS="x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin"
names() { # names VERSION : the expected set, one per line, unsorted on purpose
  local v="$1" t p
  printf 'restactd-runners-v%s.tar.gz\n' "$v"
  printf 'restactd-docs-v%s.tar.gz\nrestactd-docs-v%s.tar.gz.sha256\n' "$v" "$v"
  for p in wasm-runner py-runner js-runner restact-conformance restact restactd-full restactd; do printf '%s-v%s.cdx.json\n' "$p" "$v"; done
  for t in $TARGETS; do for p in restact-conformance restact restactd-full restactd; do printf '%s-v%s-%s.tar.gz\n' "$p" "$v" "$t"; done; done
}
mkset() { # mkset DIR VERSION : a complete asset directory with distinct contents
  local d="$1" v="$2" n
  rm -rf "$d"; mkdir -p "$d"
  while IFS= read -r n; do printf 'payload %s\n' "$n" > "$d/$n"; done < <(names "$v")
}
run() { # run DIR VERSION -> OUT ERR RC
  OUT="$("$S" "$@" 2>"$TMP/err")"; RC=$?; ERR="$(cat "$TMP/err")"
}
refused() { # refused DESC DIR VERSION WORD
  local desc="$1" d="$2" v="$3" word="$4"
  run "$d" "$v"
  if [ "$RC" -eq 1 ] && [ -z "$OUT" ] && [ ! -e "$d/checksums.txt" ] && printf '%s' "$ERR" | grep -qiE -- "$word"; then ok "$desc"
  else bad "$desc" "rc=$RC (want 1) stdout=[$OUT] checksums.txt exists=$([ -e "$d/checksums.txt" ] && echo yes || echo no) stderr=[$ERR] (want /$word/)"; fi
}

# ---- a good set -------------------------------------------------------------------------------------
A="$TMP/good"; mkset "$A" 0.1.0
run "$A" 0.1.0
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "a complete set exits 0 with nothing on stdout" || bad "a complete set exits 0 with nothing on stdout" "rc=$RC stdout=[$OUT] stderr=[$ERR]"
if [ -f "$A/checksums.txt" ]; then ok "checksums.txt is written into the assets directory"; else bad "checksums.txt is written into the assets directory"; fi
if [ "$(wc -l < "$A/checksums.txt")" -eq 22 ]; then ok "checksums.txt lists exactly the 22 expected files"; else bad "checksums.txt lists exactly the 22 expected files" "$(wc -l < "$A/checksums.txt") lines"; fi
if (cd "$A" && sha256sum -c checksums.txt >/dev/null 2>&1); then ok "every line verifies with sha256sum -c (bare names, sha256sum format)"; else bad "sha256sum -c checksums.txt fails"; fi
if ! grep -q 'checksums.txt' "$A/checksums.txt"; then ok "checksums.txt does not list itself"; else bad "checksums.txt lists itself"; fi
if grep -q "restactd-runners-v0.1.0.tar.gz" "$A/checksums.txt"; then ok "the runners tarball is in the assets set"; else bad "the runners tarball is missing from checksums.txt"; fi
if grep -q "  restactd-docs-v0.1.0.tar.gz\$" "$A/checksums.txt"; then ok "the docs tarball is listed as an asset"; else bad "the docs tarball is missing from checksums.txt"; fi
if grep -q "  restactd-docs-v0.1.0.tar.gz.sha256\$" "$A/checksums.txt"; then ok "the docs .sha256 is listed as an asset"; else bad "the docs .sha256 is missing from checksums.txt"; fi
# Deterministic order: byte-wise (C) sorted, whatever the caller's locale, and identical across runs.
want="$(names 0.1.0 | LC_ALL=C sort)"
got="$(awk '{print $2}' "$A/checksums.txt")"
if [ "$got" = "$want" ]; then ok "the lines are in C-locale byte order"; else bad "the lines are in C-locale byte order" "$(diff <(printf '%s\n' "$want") <(printf '%s\n' "$got") | head -4)"; fi
cp "$A/checksums.txt" "$TMP/first"
B="$TMP/good-b"; mkset "$B" 0.1.0
LC_ALL=en_US.UTF-8 "$S" "$B" 0.1.0 >/dev/null 2>&1
if cmp -s "$TMP/first" "$B/checksums.txt"; then ok "the output does not depend on the caller's locale or on file creation order"; else bad "the output differs with the caller's locale"; fi
run "$A" 0.1.0
if [ "$RC" -eq 0 ] && cmp -s "$TMP/first" "$A/checksums.txt"; then ok "a re-run over a directory holding an earlier checksums.txt succeeds and is identical"; else bad "a re-run over an earlier checksums.txt" "rc=$RC stderr=[$ERR]"; fi
A2="$TMP/rc"; mkset "$A2" 0.1.0-rc.1
run "$A2" 0.1.0-rc.1
[ "$RC" -eq 0 ] && grep -q 'restactd-runners-v0.1.0-rc.1.tar.gz' "$A2/checksums.txt" && ok "a candidate version derives candidate names" || bad "a candidate version derives candidate names" "rc=$RC stderr=[$ERR]"

# ---- the exact set: extras and gaps fail, naming the file, before any checksum is written --------------
D="$TMP/extra"; mkset "$D" 0.1.0; echo x > "$D/stray.tar.gz"
refused "an extra file is refused, naming it" "$D" 0.1.0 'stray\.tar\.gz'
D="$TMP/extra-notes"; mkset "$D" 0.1.0; echo x > "$D/notes.md"
refused "a notes.md in the directory is refused (notes are written after the checksums)" "$D" 0.1.0 'notes\.md'
D="$TMP/extra-dir"; mkset "$D" 0.1.0; mkdir "$D/sub"
refused "a subdirectory is refused" "$D" 0.1.0 'sub'
D="$TMP/missing"; mkset "$D" 0.1.0; rm "$D/restactd-full-v0.1.0-aarch64-apple-darwin.tar.gz"
refused "a missing archive is refused, naming it" "$D" 0.1.0 'restactd-full-v0.1.0-aarch64-apple-darwin'
D="$TMP/no-runners"; mkset "$D" 0.1.0; rm "$D/restactd-runners-v0.1.0.tar.gz"
refused "a missing runners tarball is refused" "$D" 0.1.0 'runners'
D="$TMP/wrong-ver"; mkset "$D" 0.1.0
refused "a set built for another version is refused" "$D" 0.2.0 'restactd|missing|extra|v0\.2\.0'
D="$TMP/no-sbom"; mkset "$D" 0.1.0; rm "$D/restactd-full-v0.1.0.cdx.json"
refused "a missing SBOM is refused, naming it" "$D" 0.1.0 'restactd-full-v0\.1\.0\.cdx\.json'
D="$TMP/no-docs"; mkset "$D" 0.1.0; rm "$D/restactd-docs-v0.1.0.tar.gz"
refused "a missing docs tarball is refused, naming it" "$D" 0.1.0 'restactd-docs-v0\.1\.0\.tar\.gz'
D="$TMP/no-docs-sha"; mkset "$D" 0.1.0; rm "$D/restactd-docs-v0.1.0.tar.gz.sha256"
refused "a missing docs .sha256 is refused, naming it" "$D" 0.1.0 'restactd-docs-v0\.1\.0\.tar\.gz\.sha256'
D="$TMP/docs-other-ver"; mkset "$D" 0.1.0; mv "$D/restactd-docs-v0.1.0.tar.gz" "$D/restactd-docs-v0.2.0.tar.gz"; mv "$D/restactd-docs-v0.1.0.tar.gz.sha256" "$D/restactd-docs-v0.2.0.tar.gz.sha256"
refused "docs files for another version are refused" "$D" 0.1.0 'restactd-docs-v0\.(1|2)\.0'
D="$TMP/docs-dir"; mkset "$D" 0.1.0; rm "$D/restactd-docs-v0.1.0.tar.gz.sha256"; mkdir "$D/restactd-docs-v0.1.0.tar.gz.sha256"
refused "a docs .sha256 that is a directory is refused" "$D" 0.1.0 'sha256|regular'
D="$TMP/empty"; mkdir -p "$D"
refused "an empty directory is refused" "$D" 0.1.0 'missing|restactd'
D="$TMP/dup-name"; mkset "$D" 0.1.0; echo x > "$D/restactd-v0.1.0-x86_64-unknown-linux-musl.tar.gz"
refused "an unexpected target is refused" "$D" 0.1.0 'musl'

# ---- inputs it must refuse ----------------------------------------------------------------------------
D="$TMP/meta"; mkset "$D" 0.1.0
refused "a VERSION with shell metacharacters is refused" "$D" '0.1.0;touch${IFS}pwned' 'version'
[ ! -e "$D/pwned" ] && [ ! -e "$PWD/pwned" ] && ok "a metacharacter VERSION executes nothing" || bad "a metacharacter VERSION created a file"
refused "a VERSION with a v prefix is refused" "$D" v0.1.0 'version'
refused "a VERSION with a newline is refused" "$D" "$(printf '0.1.0\n../x')" 'version'
run "$TMP/nonexistent" 0.1.0
[ "$RC" -eq 1 ] && [ -z "$OUT" ] && ok "a missing assets directory is refused" || bad "a missing assets directory is refused" "rc=$RC stdout=[$OUT]"
run
[ "$RC" -eq 2 ] && [ -z "$OUT" ] && ok "no arguments is a usage error (exit 2)" || bad "no arguments is a usage error (exit 2)" "rc=$RC"
run "$A"
[ "$RC" -eq 2 ] && ok "a missing VERSION is a usage error (exit 2)" || bad "a missing VERSION is a usage error (exit 2)" "rc=$RC"

# ---- --x86-only (r2 finding 4): the private repository's dry run ------------------------------------------
X="$TMP/x86"; mkset "$X" 0.1.0
find "$X" -type f \( -name '*aarch64*' -o -name 'restactd-docs-*' -o -name '*.cdx.json' \) -delete
run --x86-only "$X" 0.1.0
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && [ "$(wc -l < "$X/checksums.txt")" -eq 5 ] && ok "--x86-only: the 4 x86_64 archives and the runners tarball (5 lines) pass" || bad "--x86-only: the x86_64 archives and the runners tarball pass" "rc=$RC err=[$ERR]"
if awk '{print $2}' "$X/checksums.txt" | grep -qE 'aarch64'; then bad "--x86-only lists no aarch64 archive"; else ok "--x86-only lists no aarch64 archive"; fi
X2="$TMP/x86-extra"; mkset "$X2" 0.1.0
run --x86-only "$X2" 0.1.0
if [ "$RC" -eq 1 ] && [ ! -e "$X2/checksums.txt" ] && printf '%s' "$ERR" | grep -q aarch64; then ok "--x86-only refuses an aarch64 archive as unexpected"; else bad "--x86-only refuses an aarch64 archive as unexpected" "rc=$RC err=[$ERR]"; fi
X3="$TMP/x86-missing"; mkset "$X3" 0.1.0; find "$X3" \( -name '*aarch64*' -o -name 'restactd-docs-*' -o -name '*.cdx.json' \) -delete; rm "$X3/restact-v0.1.0-x86_64-unknown-linux-gnu.tar.gz"
run --x86-only "$X3" 0.1.0
if [ "$RC" -eq 1 ] && [ ! -e "$X3/checksums.txt" ] && printf '%s' "$ERR" | grep -q 'restact-v0.1.0-x86_64'; then ok "--x86-only still refuses a missing x86_64 archive"; else bad "--x86-only still refuses a missing x86_64 archive" "rc=$RC err=[$ERR]"; fi
run "$X" 0.1.0
if [ "$RC" -eq 1 ] && printf '%s' "$ERR" | grep -q aarch64; then ok "without --x86-only a set lacking the aarch64 archives is refused"; else bad "without --x86-only a set lacking the aarch64 archives is refused" "rc=$RC err=[$ERR]"; fi
X4="$TMP/x86-docs"; mkset "$X4" 0.1.0
find "$X4" -type f -name '*aarch64*' -delete
run --x86-only "$X4" 0.1.0
if [ "$RC" -eq 1 ] && [ ! -e "$X4/checksums.txt" ] && printf '%s' "$ERR" | grep -q 'restactd-docs-v0.1.0.tar.gz'; then ok "--x86-only does not expect the docs files and refuses them as unexpected (the docs job is skipped there)"; else bad "--x86-only refuses the docs files as unexpected" "rc=$RC err=[$ERR]"; fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
