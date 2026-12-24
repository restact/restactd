#!/usr/bin/env bash
# Tests for scripts/release/build-target.sh (restact#485 PR-3 review C1): the one script that builds, packages and smokes
# one release target, run by the release-build composite action and by release-local.sh. Stub build and smoke scripts
# and the real package.sh in a scratch tree; no Docker, no cargo.
#   - usage and argument errors exit 2; a target that is not this host's is refused (no cross builds);
#   - a VERSION that is neither the crate version nor *-dev is refused;
#   - missing runners or fixtures are refused, naming the directory, before any build; so is a missing release/notices file;
#   - the happy path builds with the right arguments, writes the four per-target tarballs, then smokes the slim
#     tarball with the conformance tarball and the full tarball, in that order, after every package;
#   - SKIP_SMOKE=1 skips the smoke; a failing smoke fails the script.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/build-target-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }

if [ ! -x "$HERE/build-target.sh" ]; then
  bad "scripts/release/build-target.sh exists and is executable"
  printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi
case "$(uname -s):$(uname -m)" in
  Linux:x86_64) HOST=x86_64-unknown-linux-gnu; OTHER=aarch64-unknown-linux-gnu ;;
  Linux:aarch64|Linux:arm64) HOST=aarch64-unknown-linux-gnu; OTHER=x86_64-unknown-linux-gnu ;;
  Darwin:arm64) HOST=aarch64-apple-darwin; OTHER=x86_64-unknown-linux-gnu ;;
  Darwin:x86_64) HOST=x86_64-apple-darwin; OTHER=x86_64-unknown-linux-gnu ;;
  *) printf 'skip: unsupported host\n'; exit 0 ;;
esac
V=1.2.3

mkdir -p "$TMP/bin"
printf '#!/bin/sh\nexit 0\n' > "$TMP/bin/docker"; chmod +x "$TMP/bin/docker"
setup() { # setup DIR [CRATE_VERSION] : a scratch checkout with stubs around the real build-target.sh and package.sh
  local d="$1"
  mkdir -p "$d/scripts/release" "$d/runners" "$d/fixtures" "$d/dist"
  cp "$HERE/build-target.sh" "$HERE/package.sh" "$d/scripts/release/"
  for b in build-linux build-binaries; do
    cat > "$d/scripts/release/$b.sh" <<'S'
#!/usr/bin/env bash
printf '%s %s\n' "$(basename "$0")" "$*" >> "$STUB_LOG"
out=""; while [ $# -gt 0 ]; do [ "$1" = --out ] && out="$2"; shift; done
mkdir -p "$out"; for f in restactd restactd-full restact restact-conformance; do echo "bin-$f" > "$out/$f"; done
S
  done
  cat > "$d/scripts/release/smoke.sh" <<'S'
#!/usr/bin/env bash
printf 'smoke.sh %s\n' "$*" >> "$STUB_LOG"
for a in "$@"; do case "$a" in *.tar.gz) [ -f "$a" ] || { echo "smoke: $a missing" >&2; exit 2; } ;; esac; done
exit "${SMOKE_RC:-0}"
S
  chmod +x "$d"/scripts/release/*.sh
  printf '[workspace.package]\nversion = "%s"\n' "${2:-$V}" > "$d/Cargo.toml"
  mkdir -p "$d/sdk/js" "$d/sdk/python"; echo 'declare const obj: unknown;' > "$d/sdk/js/restact.d.ts"; echo 'declare function atob(s: string): string;' > "$d/sdk/js/restact-web.d.ts"; echo 'obj: object' > "$d/sdk/python/restact.pyi"; echo 'from restact import obj' > "$d/sdk/python/__builtins__.pyi"
  printf 'readme\n' > "$d/README.md"; printf '# Changelog\n' > "$d/CHANGELOG.md"; printf 'licence\n' > "$d/LICENSE"
  printf 'js\n' > "$d/runners/js_runner.wasm"; printf 'py\n' > "$d/runners/py_runner.wasm"; printf 'aa  js_runner.wasm\nbb  py_runner.wasm\n' > "$d/runners/SHA256SUMS"
  for f in demo.wasm word_count.wasm netizen.wasm http_probe.wasm http_probe_query.wasm obj_probe_wscope_sdk.wasm obj_probe_sdk.wasm bytes_sdk.wasm counter.js; do echo "$f" > "$d/fixtures/$f"; done
  mkdir -p "$d/release/notices"
  for n in restactd restactd-full restact restact-conformance; do printf 'notices %s\n' "$n" > "$d/release/notices/$n-$HOST.txt"; done
  (cd "$d" && git init -q . && git -c user.email=a@b -c user.name=n add -A && git -c user.email=a@b -c user.name=n commit -qm x)
}
bt() { # bt DIR ARGS... : runs the scratch build-target.sh; sets OUT ERR RC and the stub log
  local d="$1"; shift
  : > "$TMP/log"
  _o="$(cd "$d" && PATH="$TMP/bin:$PATH" STUB_LOG="$TMP/log" RUNNERS_DIR="${RUNNERS_DIR-$d/runners}" FIXTURES_DIR="${FIXTURES_DIR-$d/fixtures}" OUT="$d/dist" scripts/release/build-target.sh "$@" 2>"$TMP/err")"; RC=$?
  ERR="$(cat "$TMP/err")"
}

S1="$TMP/s1"; setup "$S1"
bt "$S1"; [ "$RC" -eq 2 ] && ok "no arguments is a usage error" || bad "no arguments is a usage error" "rc=$RC $ERR"
bt "$S1" "$HOST"; [ "$RC" -eq 2 ] && ok "a missing VERSION is a usage error" || bad "a missing VERSION is a usage error" "rc=$RC $ERR"
bt "$S1" "$HOST" v1.2.3; [ "$RC" -eq 2 ] && ok "a VERSION with a leading v is a usage error" || bad "a VERSION with a leading v is a usage error" "rc=$RC $ERR"
bt "$S1" "$OTHER" "$V"
if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q 'build-target:' && [ ! -s "$TMP/log" ]; then ok "a target that is not this host's is refused before any build (no cross builds)"; else bad "a target that is not this host's is refused before any build" "rc=$RC err=[$ERR] log=[$(cat "$TMP/log")]"; fi
bt "$S1" "$HOST" 9.9.9
if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q '1\.2\.3' && [ ! -s "$TMP/log" ]; then ok "a VERSION that is not the crate version is refused, naming the crate version"; else bad "a VERSION that is not the crate version is refused" "rc=$RC err=[$ERR]"; fi
RUNNERS_DIR="$TMP/nope" bt "$S1" "$HOST" "$V"
if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q "$TMP/nope" && [ ! -s "$TMP/log" ]; then ok "missing runners are refused, naming the directory, before any build"; else bad "missing runners are refused" "rc=$RC err=[$ERR]"; fi
FIXTURES_DIR="$TMP/nofix" bt "$S1" "$HOST" "$V"
if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q "$TMP/nofix" && [ ! -s "$TMP/log" ]; then ok "missing fixtures are refused, naming the directory, before any build"; else bad "missing fixtures are refused" "rc=$RC err=[$ERR]"; fi

# Each fixture the conformance tarball carries is required, so a missing one is refused before any build.
for fx in http_probe_query.wasm obj_probe_wscope_sdk.wasm obj_probe_sdk.wasm bytes_sdk.wasm; do
  SF="$TMP/sf-$fx"; setup "$SF"; rm "$SF/fixtures/$fx"
  bt "$SF" "$HOST" "$V"
  if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q "$fx" && [ ! -s "$TMP/log" ]; then ok "a missing $fx fixture is refused, naming it, before any build"; else bad "a missing $fx fixture is refused before any build" "rc=$RC err=[$ERR] log=[$(head -2 "$TMP/log")]"; fi
done

# A missing notices file for any of the four products is refused, naming it, before any build.
for np in restactd restactd-full restact restact-conformance; do
  S5="$TMP/s5-$np"; setup "$S5"; rm "$S5/release/notices/$np-$HOST.txt"
  bt "$S5" "$HOST" "$V"
  if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q "release/notices/$np-$HOST.txt" && [ ! -s "$TMP/log" ]; then ok "a missing $np notices file is refused, naming it, before any build"; else bad "a missing $np notices file is refused before any build" "rc=$RC err=[$ERR] log=[$(head -2 "$TMP/log")]"; fi
done

# The happy path.
S2="$TMP/s2"; setup "$S2"
bt "$S2" "$HOST" "$V"
[ "$RC" -eq 0 ] && ok "a build of the host target exits 0" || bad "a build of the host target exits 0" "rc=$RC $ERR"
n=0; for p in restactd restactd-full restact restact-conformance; do [ -s "$S2/dist/$p-v$V-$HOST.tar.gz" ] && n=$((n + 1)); done
[ "$n" -eq 4 ] && ok "the four per-target tarballs are written, named product-vV-target" || bad "the four per-target tarballs are written" "$(ls "$S2/dist")"
[ ! -e "$S2/dist/restactd-runners-v$V.tar.gz" ] && ok "the runners tarball is not packed per target" || bad "the runners tarball is not packed per target"
case "$HOST" in
  *linux*) grep -q "^build-linux.sh .*--release-version $V" "$TMP/log" && grep -q -- "--arch ${HOST%%-*}" "$TMP/log" && ok "Linux builds through build-linux.sh --arch with the release version" || bad "Linux builds through build-linux.sh --arch with the release version" "$(cat "$TMP/log")" ;;
  *) grep -q "^build-binaries.sh .*--release-version $V" "$TMP/log" && ok "macOS builds natively through build-binaries.sh with the release version" || bad "macOS builds natively through build-binaries.sh" "$(cat "$TMP/log")" ;;
esac
slim="$(grep -n "^smoke.sh .*restactd-v$V-$HOST.tar.gz --flavour slim" "$TMP/log" | head -1)"
full="$(grep -n "^smoke.sh .*restactd-full-v$V-$HOST.tar.gz --flavour full" "$TMP/log" | head -1)"
if [ -n "$slim" ] && [ -n "$full" ] && printf '%s' "$slim" | grep -q "restact-conformance-v$V-$HOST.tar.gz" && ! printf '%s' "$full" | grep -q conformance; then ok "smoke runs on the slim tarball with the conformance tarball, and on the full tarball"; else bad "smoke runs on the slim tarball with the conformance tarball, and on the full tarball" "$(cat "$TMP/log")"; fi
if printf '%s' "$slim" | grep -q -- "--client .*restact-v$V-$HOST.tar.gz"; then ok "the slim smoke gets the restact tarball through --client"; else bad "the slim smoke gets the restact tarball through --client" "$slim"; fi
tar -tzf "$S2/dist/restact-conformance-v$V-$HOST.tar.gz" | grep -q 'fixtures/counter.js' && ok "the conformance tarball carries the fixtures from FIXTURES_DIR" || bad "the conformance tarball carries the fixtures from FIXTURES_DIR"
tar -tzf "$S2/dist/restactd-v$V-$HOST.tar.gz" | grep -q 'share/restactd/runners/js_runner.wasm' && ok "the server tarballs carry the runners from RUNNERS_DIR" || bad "the server tarballs carry the runners from RUNNERS_DIR"
# The editor stubs come from the checkout root (--docs "$ROOT"): the server tarballs and the client carry them, the conformance one does not.
for st in js/restact.d.ts js/restact-web.d.ts python/restact.pyi python/__builtins__.pyi; do
  for pr in restactd restactd-full; do
    tar -tzf "$S2/dist/$pr-v$V-$HOST.tar.gz" | grep -qx "$pr-v$V-$HOST/share/restactd/types/$st" && ok "the $pr tarball carries share/restactd/types/$st" || bad "the $pr tarball carries share/restactd/types/$st"
  done
  tar -tzf "$S2/dist/restact-v$V-$HOST.tar.gz" | grep -qx "restact-v$V-$HOST/share/restact/types/$st" && ok "the restact tarball carries share/restact/types/$st" || bad "the restact tarball carries share/restact/types/$st"
done
tar -tzf "$S2/dist/restact-conformance-v$V-$HOST.tar.gz" | grep -q '/types/' && bad "the conformance tarball carries editor stubs" || ok "the conformance tarball carries no editor stubs"

# SKIP_SMOKE, a failing smoke, and a *-dev version.
S3="$TMP/s3"; setup "$S3"
: > "$TMP/log"; _o="$(cd "$S3" && PATH="$TMP/bin:$PATH" STUB_LOG="$TMP/log" RUNNERS_DIR="$S3/runners" FIXTURES_DIR="$S3/fixtures" OUT="$S3/dist" SKIP_SMOKE=1 scripts/release/build-target.sh "$HOST" "$V" 2>&1)"; RC=$?
if [ "$RC" -eq 0 ] && ! grep -q '^smoke.sh' "$TMP/log"; then ok "SKIP_SMOKE=1 skips the smoke"; else bad "SKIP_SMOKE=1 skips the smoke" "rc=$RC"; fi
S4="$TMP/s4"; setup "$S4"
: > "$TMP/log"; _o="$(cd "$S4" && PATH="$TMP/bin:$PATH" STUB_LOG="$TMP/log" SMOKE_RC=1 RUNNERS_DIR="$S4/runners" FIXTURES_DIR="$S4/fixtures" OUT="$S4/dist" scripts/release/build-target.sh "$HOST" "$V" 2>&1)"; RC=$?
[ "$RC" -ne 0 ] && ok "a failing smoke fails the script" || bad "a failing smoke fails the script"
S5="$TMP/s5"; setup "$S5"
bt "$S5" "$HOST" 0.0.0-dev
if [ "$RC" -eq 0 ] && ! grep -q 'release-version' "$TMP/log" && [ -s "$S5/dist/restactd-v0.0.0-dev-$HOST.tar.gz" ]; then ok "a *-dev version builds without --release-version"; else bad "a *-dev version builds without --release-version" "rc=$RC $ERR $(cat "$TMP/log")"; fi

# A nightly version is <crate version>-nightly.YYYYMMDD[.N]: stamped as the crate version (the binaries print it),
# named with the full nightly version. Any other prerelease label, or a nightly on another base, is refused.
NV="$V-nightly.20261112"
S6="$TMP/s6"; setup "$S6"
bt "$S6" --check "$HOST" "$NV"; [ "$RC" -eq 0 ] && ok "--check accepts $NV" || bad "--check accepts $NV" "rc=$RC $ERR"
bt "$S6" --check "$HOST" "$NV.2"; [ "$RC" -eq 0 ] && ok "--check accepts a numbered nightly ($NV.2)" || bad "--check accepts $NV.2" "rc=$RC $ERR"
bt "$S6" --check "$HOST" "$NV.17"; [ "$RC" -eq 0 ] && ok "--check accepts a two-digit nightly number" || bad "--check accepts $NV.17" "rc=$RC $ERR"
for badv in "1.2.4-nightly.20261112" "0.0.0-nightly.20261112" "1.2.3-nightly.2026111" "1.2.3-nightly.202611123" "1.2.3-nightly.20261112.0" "1.2.3-nightly.20261112.01" \
            "1.2.3-nightly.20261112.2.3" "1.2.3-nightly.20261112x" "1.2.3-nightly." "1.2.3-nightly" "1.2.3-nightlyX.20261112" "1.2.3-nightly.2026111a" "1.2.3-Nightly.20261112" \
            "1.2.3-beta.1" "1.2.3-rc.1" "1.2.3-alpha" "1.2.3+nightly.20261112" ; do
  bt "$S6" --check "$HOST" "$badv"
  if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q 'build-target\|usage'; then ok "--check refuses $badv"; else bad "--check refuses $badv" "rc=$RC err=[$ERR]"; fi
done
# A nightly on a workspace at another version names the crate version in the refusal.
bt "$S6" --check "$HOST" "9.9.9-nightly.20261112"
if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q '1\.2\.3'; then ok "a nightly on another base version is refused, naming the crate version"; else bad "a nightly on another base version is refused, naming the crate version" "rc=$RC err=[$ERR]"; fi

S7="$TMP/s7"; setup "$S7"
bt "$S7" "$HOST" "$NV"
[ "$RC" -eq 0 ] && ok "a nightly build exits 0" || bad "a nightly build exits 0" "rc=$RC $ERR"
n=0; for p in restactd restactd-full restact restact-conformance; do [ -s "$S7/dist/$p-v$NV-$HOST.tar.gz" ] && n=$((n + 1)); done
[ "$n" -eq 4 ] && ok "the four tarballs carry the full nightly version in their names" || bad "the four tarballs carry the full nightly version in their names" "$(ls "$S7/dist")"
case "$HOST" in
  *linux*) grep -q "^build-linux.sh .*--release-version $V\( \|\$\)" "$TMP/log" && ok "Linux stamps the crate version, not the nightly one" || bad "Linux stamps the crate version, not the nightly one" "$(cat "$TMP/log")" ;;
  *) grep -q "^build-binaries.sh .*--release-version $V\( \|\$\)" "$TMP/log" && ok "macOS stamps the crate version, not the nightly one" || bad "macOS stamps the crate version, not the nightly one" "$(cat "$TMP/log")" ;;
esac
if [ -s "$TMP/log" ] && ! grep -q -- "--release-version [^ ]*nightly" "$TMP/log"; then ok "no build script is told a nightly release version"; else bad "a build script was given the nightly version" "$(cat "$TMP/log")"; fi
slim="$(grep -n "^smoke.sh .*restactd-v$NV-$HOST.tar.gz --flavour slim" "$TMP/log" | head -1)"
full="$(grep -n "^smoke.sh .*restactd-full-v$NV-$HOST.tar.gz --flavour full" "$TMP/log" | head -1)"
if [ -n "$slim" ] && [ -n "$full" ] && printf '%s' "$slim" | grep -q "restact-conformance-v$NV-$HOST.tar.gz" && printf '%s' "$slim" | grep -q -- "--client .*restact-v$NV-$HOST.tar.gz"; then ok "a nightly is smoked on the slim tarball with the conformance and restact tarballs, and on the full one"; else bad "a nightly is smoked on the slim tarball with the conformance and restact tarballs, and on the full one" "$(cat "$TMP/log")"; fi
S8="$TMP/s8"; setup "$S8"
bt "$S8" "$HOST" "$NV.3"
if [ "$RC" -eq 0 ] && [ -s "$S8/dist/restact-conformance-v$NV.3-$HOST.tar.gz" ]; then ok "a numbered nightly builds and is named with its number"; else bad "a numbered nightly builds and is named with its number" "rc=$RC $ERR $(ls "$S8/dist")"; fi
S9="$TMP/s9"; setup "$S9"
bt "$S9" "$HOST" "1.2.3-beta.1"
if [ "$RC" -ne 0 ] && [ ! -s "$TMP/log" ]; then ok "a non-nightly prerelease label is refused before any build"; else bad "a non-nightly prerelease label is refused before any build" "rc=$RC log=[$(cat "$TMP/log")]"; fi

# On a release-candidate crate the nightly is <crate>.nightly.D[.N]: dots, so it sorts between rc.N and rc.N+1. The
# binaries are stamped with the whole crate version, rc label included. The two shapes never mix.
CV="$V-rc.1"; RNV="$CV.nightly.20261112"
R1="$TMP/r1"; setup "$R1" "$CV"
for goodv in "$CV" "$RNV" "$RNV.2" "$RNV.17"; do
  bt "$R1" --check "$HOST" "$goodv"
  [ "$RC" -eq 0 ] && ok "rc crate: --check accepts $goodv" || bad "rc crate: --check accepts $goodv" "rc=$RC $ERR"
done
for badv in "$CV-nightly.20261112" "$V-nightly.20261112" "$V-rc.2.nightly.20261112" "$V.nightly.20261112" "$CV.nightly" "$CV.nightly." "$CV.nightly.2026111" \
            "$CV.nightly.202611123" "$CV.nightly.20261112.0" "$CV.nightly.20261112.01" "$CV.nightly.20261112.2.3" "$CV.nightly.20261112x" "$CV.Nightly.20261112"; do
  bt "$R1" --check "$HOST" "$badv"
  if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q 'build-target\|usage'; then ok "rc crate: --check refuses $badv"; else bad "rc crate: --check refuses $badv" "rc=$RC err=[$ERR]"; fi
done
bt "$S6" --check "$HOST" "$V-rc.1.nightly.20261112"
if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q 'build-target:'; then ok "a plain crate refuses $V-rc.1.nightly.20261112"; else bad "a plain crate refuses $V-rc.1.nightly.20261112" "rc=$RC err=[$ERR]"; fi

R2="$TMP/r2"; setup "$R2" "$CV"
bt "$R2" "$HOST" "$RNV.2"
[ "$RC" -eq 0 ] && ok "rc crate: a nightly build exits 0" || bad "rc crate: a nightly build exits 0" "rc=$RC $ERR"
n=0; for p in restactd restactd-full restact restact-conformance; do [ -s "$R2/dist/$p-v$RNV.2-$HOST.tar.gz" ] && n=$((n + 1)); done
[ "$n" -eq 4 ] && ok "rc crate: the four tarballs carry the full nightly label" || bad "rc crate: the four tarballs carry the full nightly label" "$(ls "$R2/dist")"
case "$HOST" in *linux*) builder=build-linux ;; *) builder=build-binaries ;; esac
if grep -q "^$builder.sh .*--release-version $CV\( \|\$\)" "$TMP/log" && ! grep -q -- "--release-version [^ ]*nightly" "$TMP/log"; then ok "rc crate: a nightly is stamped with $CV, not the plain or the nightly version"; else bad "rc crate: a nightly is stamped with $CV, not the plain or the nightly version" "$(cat "$TMP/log")"; fi
if grep -q "^smoke.sh .*restactd-v$RNV.2-$HOST.tar.gz --flavour slim" "$TMP/log" && grep -q "^smoke.sh .*restactd-full-v$RNV.2-$HOST.tar.gz --flavour full" "$TMP/log"; then ok "rc crate: both flavours of the nightly are smoked"; else bad "rc crate: both flavours of the nightly are smoked" "$(cat "$TMP/log")"; fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
