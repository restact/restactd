#!/usr/bin/env bash
# Tests for scripts/release/stage-images.sh (restact#485 T11, r2 findings 4 and 8) with a fake docker.
#   - all six tarballs present: builds linux/amd64,linux/arm64, prints slim= and full= on stdout only;
#   - a missing tarball outside --amd64-only is REFUSED before any docker call (never skipped silently);
#   - --amd64-only: the arm64 tarballs may be absent, the amd64 ones may not; builds linux/amd64 only;
#   - a failing `docker load` fails the script;
#   - differing builds are refused;
#   - each tarball's THIRD-PARTY-LICENSES.txt is staged beside bin/ in dist/<flavour>/linux-<arch>/, byte for byte
#     (the image Dockerfile copies it), and a tarball without it is refused before any docker call;
#   - each tarball's share/restactd/types tree is staged beside bin/ in dist/<flavour>/linux-<arch>/share/restactd/types/,
#     byte for byte (the image Dockerfile copies it to /usr/local/share/restactd/types/), and a tarball without the
#     four stubs, or with one of them empty, is refused before any docker call, naming the file; the staged tree is
#     0755 directories and 0644 files whatever modes the tarball held.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/stage-images-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }
V=1.0.0
C=0123456789abcdef0123456789abcdef01234567

mkdir "$TMP/bin"
cat > "$TMP/bin/docker" <<'D'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$FAKE_LOG"
sha() { printf '%s' "$1" | sha256sum | cut -d' ' -f1; }
# A complete OCI layout: index.json -> index blob -> per-platform manifest blobs -> config blobs, so the
# script can read the archive's amd64 config digest (the loaded image must carry it).
layout() { # layout DEST PLATFORMS SUFFIX
  local dest="$1" plat="$2" sfx="$3" d ms="" arch cd_ m md idx idd
  d="$(mktemp -d "${TMPDIR:-/tmp}/oci-layout.XXXXXX")"; mkdir -p "$d/blobs/sha256"
  for arch in amd64 arm64; do
    case "$plat" in *"linux/$arch"*) ;; *) continue ;; esac
    cd_="$(sha "config-$arch$sfx")"; printf 'config-%s%s' "$arch" "$sfx" > "$d/blobs/sha256/$cd_"
    m="{\"config\":{\"digest\":\"sha256:$cd_\"}}"; md="$(sha "$m")"; printf '%s' "$m" > "$d/blobs/sha256/$md"
    ms="$ms${ms:+,}{\"digest\":\"sha256:$md\",\"platform\":{\"os\":\"linux\",\"architecture\":\"$arch\"}}"
  done
  idx="{\"manifests\":[$ms]}"; idd="$(sha "$idx")"; printf '%s' "$idx" > "$d/blobs/sha256/$idd"
  printf '{"manifests":[{"mediaType":"application/vnd.oci.image.index.v1+json","digest":"sha256:%s"}]}\n' "$idd" > "$d/index.json"
  tar -cf "$dest" -C "$d" index.json blobs; rm -rf "$d"
}
case "$1 $2" in
  "buildx create"|"buildx rm") exit 0 ;;
  "buildx build")
    [ "${FAKE_BUILD_FAIL:-}" = 1 ] && { echo "fake docker: build failed" >&2; exit 1; }
    dest=""; plat=""
    for a in "$@"; do case "$a" in type=oci,dest=*) dest="${a#type=oci,dest=}"; dest="${dest%%,*}" ;; esac; done
    while [ $# -gt 0 ]; do [ "$1" = --platform ] && plat="$2"; shift; done
    printf 'PLATFORM %s\n' "$plat" >> "$FAKE_LOG"
    sfx=""; [ "${FAKE_DIFFER:-}" = 1 ] && case "$dest" in b-*) sfx=x ;; esac
    layout "$dest" "$plat" "$sfx"; exit 0 ;;
  "save -o") layout "$3" linux/amd64 "${FAKE_SAVE_SFX:-}"; exit 0 ;;
esac
case "$1" in
  load) [ "${FAKE_LOAD_FAIL:-}" = 1 ] && { echo "fake docker: load failed" >&2; exit 1; }; exit 0 ;;
  image) if [ "${FAKE_ID_MISMATCH:-}" = 1 ]; then echo sha256:0000000000000000000000000000000000000000000000000000000000000000; else printf 'sha256:%s\n' "$(sha config-amd64)"; fi; exit 0 ;;
  run) exit 0 ;;
esac
exit 0
D
chmod +x "$TMP/bin/docker"

setup() { # setup DIR : a scratch repo with every tarball
  local d="$1" product triple t n
  mkdir -p "$d/scripts/ci" "$d/dist/tarballs" "$d/dist/runners" "$d/release"
  cp "$HERE/stage-images.sh" "$d/stage-images.sh"
  printf '#!/usr/bin/env bash\nexit 0\n' > "$d/scripts/ci/image-structure.sh"; cp "$d/scripts/ci/image-structure.sh" "$d/scripts/ci/image-boot-smoke.sh"
  chmod +x "$d"/scripts/ci/*.sh "$d/stage-images.sh"
  printf 'aa  js_runner.wasm\nbb  py_runner.wasm\n' > "$d/dist/runners/SHA256SUMS"
  for product in restactd restactd-full; do for triple in x86_64 aarch64; do
    t="$triple-unknown-linux-gnu"; n="$product-v$V-$t"
    rm -rf "$TMP/mk/$n"; mkdir -p "$TMP/mk/$n/bin"; echo bin > "$TMP/mk/$n/bin/restactd"
    if [ -z "${NO_TYPES:-}" ]; then
      mkdir -p "$TMP/mk/$n/share/restactd/types/js" "$TMP/mk/$n/share/restactd/types/python"
      printf 'dts for %s\n' "$n" > "$TMP/mk/$n/share/restactd/types/js/restact.d.ts"
      printf 'web dts for %s\n' "$n" > "$TMP/mk/$n/share/restactd/types/js/restact-web.d.ts"
      printf 'pyi for %s\n' "$n" > "$TMP/mk/$n/share/restactd/types/python/restact.pyi"
      printf 'builtins for %s\n' "$n" > "$TMP/mk/$n/share/restactd/types/python/__builtins__.pyi"
      [ -z "${DROP_STUB:-}" ] || rm "$TMP/mk/$n/share/restactd/types/$DROP_STUB"
      [ -z "${EMPTY_STUB:-}" ] || : > "$TMP/mk/$n/share/restactd/types/$EMPTY_STUB"
      if [ -n "${ODD_MODES:-}" ]; then
        chmod 0600 "$TMP/mk/$n/share/restactd/types/js/"* "$TMP/mk/$n/share/restactd/types/python/"*
        chmod 0700 "$TMP/mk/$n/share/restactd/types/js" "$TMP/mk/$n/share/restactd/types/python" "$TMP/mk/$n/share/restactd/types"
      fi
    fi
    [ -n "${NO_NOTICE:-}" ] || printf 'notices for %s\n' "$n" > "$TMP/mk/$n/THIRD-PARTY-LICENSES.txt"
    tar -czf "$d/dist/tarballs/$n.tar.gz" -C "$TMP/mk" "$n"
  done; done
  (cd "$d" && git init -q . && git -c user.email=a@b -c user.name=n add -A && git -c user.email=a@b -c user.name=n commit -qm x)
}
run() { # run DIR ARGS... : sets OUT ERR RC and the docker log
  local d="$1"; shift
  : > "$TMP/log"
  OUT="$(cd "$d" && PATH="$TMP/bin:$PATH" FAKE_LOG="$TMP/log" ./stage-images.sh "$V" "$C" "$@" 2>"$TMP/err")"; RC=$?
  ERR="$(cat "$TMP/err")"
}

A="$TMP/all"; setup "$A"
run "$A"
[ "$RC" -eq 0 ] && ok "all tarballs present: exit 0" || bad "all tarballs present: exit 0" "rc=$RC $ERR"
printf '%s\n' "$OUT" | grep -qE '^slim=sha256:[0-9a-f]{64}$' && printf '%s\n' "$OUT" | grep -qE '^full=sha256:[0-9a-f]{64}$' && [ "$(printf '%s\n' "$OUT" | wc -l)" -eq 2 ] && ok "stdout is exactly slim= and full=" || bad "stdout is exactly slim= and full=" "[$OUT]"
grep -q 'PLATFORM linux/amd64,linux/arm64' "$TMP/log" && ok "both platforms are built" || bad "both platforms are built" "$(grep PLATFORM "$TMP/log")"
[ -f "$A/dist/slim/linux-arm64/bin/restactd" ] && [ -f "$A/dist/full/linux-amd64/bin/restactd" ] && ok "the binaries are staged for both arches" || bad "the binaries are staged for both arches"

# Third-party notices: the file each tarball carries is staged next to its binary, for the image Dockerfile.
st_ok=1
for pair in slim:restactd full:restactd-full; do
  fl="${pair%%:*}" pr="${pair#*:}"
  for pa in amd64:x86_64 arm64:aarch64; do
    f="$A/dist/$fl/linux-${pa%%:*}/THIRD-PARTY-LICENSES.txt"
    want_txt="notices for $pr-v$V-${pa#*:}-unknown-linux-gnu"
    if [ "$(cat "$f" 2>/dev/null)" != "$want_txt" ]; then st_ok=0; bad "THIRD-PARTY-LICENSES.txt staged for $fl/linux-${pa%%:*} from its own tarball" "$f: [$(cat "$f" 2>/dev/null)] want [$want_txt]"; fi
  done
done
[ "$st_ok" = 1 ] && ok "THIRD-PARTY-LICENSES.txt is staged for every flavour and arch, from the matching tarball"
# The editor stubs ride along the same way, from the matching tarball.
ty_ok=1
for fl in slim full; do
  for pa in amd64:x86_64 arm64:aarch64; do
    n="restactd-v$V-${pa#*:}-unknown-linux-gnu"; [ "$fl" = full ] && n="restactd-full-v$V-${pa#*:}-unknown-linux-gnu"
    for st in js/restact.d.ts js/restact-web.d.ts python/restact.pyi python/__builtins__.pyi; do
      f="$A/dist/$fl/linux-${pa%%:*}/share/restactd/types/$st"
      [ "$(cat "$f" 2>/dev/null)" = "$(cat "$TMP/mk/$n/share/restactd/types/$st" 2>/dev/null)" ] && [ -s "$f" ] || { ty_ok=0; bad "$st staged for $fl/linux-${pa%%:*} from its own tarball" "$f"; }
    done
  done
done
[ "$ty_ok" = 1 ] && ok "the editor stubs are staged for every flavour and arch, from the matching tarball"
Nt="$TMP/notypes"; NO_TYPES=1 setup "$Nt"
run "$Nt"
if [ "$RC" -ne 0 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -q 'stage-images:' && printf '%s' "$ERR" | grep -q 'restact.d.ts\|types'; then ok "a tarball without the editor stubs is refused, naming them"; else bad "a tarball without the editor stubs is refused, naming them" "rc=$RC out=[$OUT] err=[$ERR]"; fi
[ ! -s "$TMP/log" ] && ok "a tarball without the editor stubs is refused before any docker call" || bad "a tarball without the editor stubs is refused before any docker call" "$(head -3 "$TMP/log")"
sn=0
# One stub short, or one empty: refused naming that stub, before any docker call.
for stub in js/restact.d.ts js/restact-web.d.ts python/restact.pyi python/__builtins__.pyi; do
  for how in missing empty; do
    desc="a tarball with $how $stub"
    Ns="$TMP/stub-$((++sn))"
    case "$how" in missing) DROP_STUB=$stub setup "$Ns" ;; *) EMPTY_STUB=$stub setup "$Ns" ;; esac
    run "$Ns"
    if [ "$RC" -ne 0 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -q 'stage-images:' && printf '%s' "$ERR" | grep -qF -- "$stub"; then ok "$desc is refused, naming the stub"; else bad "$desc is refused, naming the stub" "rc=$RC out=[$OUT] err=[$ERR]"; fi
    [ ! -s "$TMP/log" ] && ok "$desc is refused before any docker call" || bad "$desc is refused before any docker call" "$(head -3 "$TMP/log")"
  done
done
# The staged tree takes the image's modes, not the tarball's.
Nm="$TMP/oddmodes"; ODD_MODES=1 setup "$Nm"
run "$Nm"
[ "$RC" -eq 0 ] && ok "a tarball with odd stub modes stages" || bad "a tarball with odd stub modes stages" "rc=$RC $ERR"
md_ok=1
for fl in slim full; do for ga in amd64 arm64; do
  td="$Nm/dist/$fl/linux-$ga/share/restactd/types"
  for dd in "$td" "$td/js" "$td/python"; do [ "$(stat -c %a "$dd" 2>/dev/null)" = 755 ] || { md_ok=0; bad "$dd is mode 0755" "$(stat -c %a "$dd" 2>&1)"; }; done
  for ff in "$td/js/restact.d.ts" "$td/js/restact-web.d.ts" "$td/python/restact.pyi" "$td/python/__builtins__.pyi"; do [ "$(stat -c %a "$ff" 2>/dev/null)" = 644 ] || { md_ok=0; bad "$ff is mode 0644" "$(stat -c %a "$ff" 2>&1)"; }; done
done; done
[ "$md_ok" = 1 ] && ok "the staged types tree is 0755 directories and 0644 files for every flavour and arch"
# Tarball extraction runs before docker; a tarball lacking the file is refused naming it, and nothing is built.
Nn="$TMP/nonotice"; NO_NOTICE=1 setup "$Nn"
run "$Nn"
if [ "$RC" -ne 0 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -q 'stage-images:' && printf '%s' "$ERR" | grep -q 'THIRD-PARTY-LICENSES'; then ok "a tarball without THIRD-PARTY-LICENSES.txt is refused, naming it"; else bad "a tarball without THIRD-PARTY-LICENSES.txt is refused, naming it" "rc=$RC out=[$OUT] err=[$ERR]"; fi
[ ! -s "$TMP/log" ] && ok "a tarball without the notices is refused before any docker call" || bad "a tarball without the notices is refused before any docker call" "$(head -3 "$TMP/log")"
# One tarball short only: the slim arm64 one.
Nw="$TMP/nonotice-one"; setup "$Nw"
n1="restactd-v$V-aarch64-unknown-linux-gnu"; rm -rf "$TMP/mk/$n1"; mkdir -p "$TMP/mk/$n1/bin"; echo bin > "$TMP/mk/$n1/bin/restactd"
tar -czf "$Nw/dist/tarballs/$n1.tar.gz" -C "$TMP/mk" "$n1"
run "$Nw"
[ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q 'THIRD-PARTY-LICENSES' && ok "one tarball without the notices is enough to refuse" || bad "one tarball without the notices is enough to refuse" "rc=$RC err=[$ERR]"
[ ! -s "$TMP/log" ] && ok "one tarball without the notices: no docker call either" || bad "one tarball without the notices: no docker call either" "$(head -3 "$TMP/log")"

# A missing arm64 tarball without --amd64-only: refused, naming the file, before any docker call.
M="$TMP/miss"; setup "$M"; rm "$M/dist/tarballs/restactd-full-v$V-aarch64-unknown-linux-gnu.tar.gz"
run "$M"
if [ "$RC" -ne 0 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -q 'stage-images:' && printf '%s' "$ERR" | grep -q 'restactd-full-v1.0.0-aarch64'; then ok "a missing tarball is refused, naming it"; else bad "a missing tarball is refused, naming it" "rc=$RC out=[$OUT] err=[$ERR]"; fi
[ ! -s "$TMP/log" ] && ok "the refusal comes before any docker call" || bad "the refusal comes before any docker call" "$(head -3 "$TMP/log")"
printf '%s' "$ERR" | grep -q 'skipped' && bad "nothing is skipped silently" "$ERR" || ok "nothing is skipped silently"
M2="$TMP/miss-amd"; setup "$M2"; rm "$M2/dist/tarballs/restactd-v$V-x86_64-unknown-linux-gnu.tar.gz"
run "$M2"; [ "$RC" -ne 0 ] && ok "a missing amd64 tarball is refused" || bad "a missing amd64 tarball is refused" "rc=$RC"

# --amd64-only.
N="$TMP/amd"; setup "$N"; rm "$N"/dist/tarballs/*aarch64*
run "$N" --amd64-only
[ "$RC" -eq 0 ] && ok "--amd64-only: arm64 tarballs may be absent" || bad "--amd64-only: arm64 tarballs may be absent" "rc=$RC $ERR"
if grep -q 'PLATFORM linux/amd64$' "$TMP/log" && ! grep -q 'arm64' "$TMP/log"; then ok "--amd64-only builds linux/amd64 only"; else bad "--amd64-only builds linux/amd64 only" "$(grep PLATFORM "$TMP/log")"; fi
N2="$TMP/amd-miss"; setup "$N2"; rm "$N2"/dist/tarballs/*aarch64* "$N2/dist/tarballs/restactd-full-v$V-x86_64-unknown-linux-gnu.tar.gz"
run "$N2" --amd64-only
[ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q 'restactd-full-v1.0.0-x86_64' && ok "--amd64-only still refuses a missing amd64 tarball" || bad "--amd64-only still refuses a missing amd64 tarball" "rc=$RC $ERR"
run "$N"; [ "$RC" -ne 0 ] && ok "without --amd64-only the same dist is refused" || bad "without --amd64-only the same dist is refused" "rc=$RC"
run "$A" --bogus; [ "$RC" -eq 2 ] && ok "an unknown flag is a usage error" || bad "an unknown flag is a usage error" "rc=$RC"

# docker load must be checked (finding 8).
L="$TMP/load"; setup "$L"
OUT="$(cd "$L" && PATH="$TMP/bin:$PATH" FAKE_LOG="$TMP/log" FAKE_LOAD_FAIL=1 ./stage-images.sh "$V" "$C" 2>"$TMP/err")"; RC=$?; ERR="$(cat "$TMP/err")"
[ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q 'stage-images:' && ok "a failing docker load fails the script" || bad "a failing docker load fails the script" "rc=$RC err=[$ERR]"

# Two differing builds are refused.
Df="$TMP/differ"; setup "$Df"
OUT="$(cd "$Df" && PATH="$TMP/bin:$PATH" FAKE_LOG="$TMP/log" FAKE_DIFFER=1 ./stage-images.sh "$V" "$C" 2>"$TMP/err")"; RC=$?; ERR="$(cat "$TMP/err")"
[ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q 'differ' && ok "differing builds are refused" || bad "differing builds are refused" "rc=$RC err=[$ERR]"

# M1: the containerd image store gives the loaded image a manifest-digest Id, so the script reads the config
# digest out of `docker save`; a matching config is accepted, a different one refused.
Cs="$TMP/cstore"; setup "$Cs"
OUT="$(cd "$Cs" && PATH="$TMP/bin:$PATH" FAKE_LOG="$TMP/log" FAKE_ID_MISMATCH=1 ./stage-images.sh "$V" "$C" 2>"$TMP/err")"; RC=$?; ERR="$(cat "$TMP/err")"
[ "$RC" -eq 0 ] && ok "containerd fallback: a Id that differs but a saved config that matches is accepted" || bad "containerd fallback: a matching saved config is accepted" "rc=$RC err=[$ERR]"
grep -q '^save -o' "$TMP/log" && ok "containerd fallback: the config digest is read out of docker save" || bad "containerd fallback: the config digest is read out of docker save" "$(cat "$TMP/log")"
Cd="$TMP/cstore-diff"; setup "$Cd"
OUT="$(cd "$Cd" && PATH="$TMP/bin:$PATH" FAKE_LOG="$TMP/log" FAKE_ID_MISMATCH=1 FAKE_SAVE_SFX=x ./stage-images.sh "$V" "$C" 2>"$TMP/err")"; RC=$?; ERR="$(cat "$TMP/err")"
[ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q 'not the archive' && ok "containerd fallback: a different saved config is refused" || bad "containerd fallback: a different saved config is refused" "rc=$RC err=[$ERR]"

# M6: builder names are unique per run and every builder this run created is removed, also when a build fails.
Bn="$TMP/builders"; setup "$Bn"
run "$Bn"
names="$(sed -n 's/^buildx create --name \([^ ]*\) .*/\1/p' "$TMP/log")"
if [ -n "$names" ] && ! printf '%s\n' "$names" | grep -vqE '^rel-[ab]-(slim|full)-[0-9]+$'; then ok "builder names carry the pid"; else bad "builder names carry the pid" "[$names]"; fi
Bf="$TMP/buildfail"; setup "$Bf"
: > "$TMP/log"; OUT="$(cd "$Bf" && PATH="$TMP/bin:$PATH" FAKE_LOG="$TMP/log" FAKE_BUILD_FAIL=1 ./stage-images.sh "$V" "$C" 2>"$TMP/err")"; RC=$?
names="$(sed -n 's/^buildx create --name \([^ ]*\) .*/\1/p' "$TMP/log")"
left=""; for nm in $names; do grep -q "^buildx rm $nm\$" "$TMP/log" || left="$left $nm"; done
if [ "$RC" -ne 0 ] && [ -n "$names" ] && [ -z "$left" ]; then ok "a failed build still removes the builders it created"; else bad "a failed build still removes the builders it created" "rc=$RC created=[$names] left=[$left]"; fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
