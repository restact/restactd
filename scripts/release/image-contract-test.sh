#!/usr/bin/env bash
# T8 rows (restact#485, the 2026-10-29 cut section 4): the release image's Dockerfile and the contract of
# the two scripts release.yml already calls, with fakes and no image build.
#   A. release/image.Dockerfile, statically (the slim and -full image, assembled from the tarball binaries).
#   B. stage-images.sh (job `image`): SOURCE_DATE_EPOCH, a digest-pinned skopeo container, two fresh
#      builders, and the smoke runs the image of THE ARCHIVE: the loaded image's config digest must equal
#      the archive's amd64 config digest (`docker image inspect --format '{{.Id}}'` on the loaded tag).
#   C. push-images.sh (job `publish`): tags per flavour and release kind, never a bare major, a tag set that
#      cannot disagree with PRERELEASE, `skopeo copy --all --preserve-digests` from a pinned container.
#   D. pins: the file is under check-image-pins and dependabot's /release docker entry; release.yml's image
#      job never builds the root Dockerfile.
set -u
export LC_ALL=C
cd "$(dirname "$0")/../.." || exit 2
TMP="$(mktemp -d "${TMPDIR:-/tmp}/image-contract-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }
row() { # row DESC CMD... : ok when CMD succeeds
  local d="$1"; shift
  if "$@" >/dev/null 2>&1; then ok "$d"; else bad "$d"; fi
}

# ======================================================================================================
# A. release/image.Dockerfile
# ======================================================================================================
DF=release/image.Dockerfile
if [ -f "$DF" ]; then
  # logical lines (continuations folded), comments dropped
  sed -e ':a;/\\$/{N;s/\\\n/ /;ba}' "$DF" | grep -vE '^[[:space:]]*#' > "$TMP/df" || true
else
  : > "$TMP/df"
fi
[ -f "$DF" ] && ok "release/image.Dockerfile exists" || bad "release/image.Dockerfile exists" "the file is missing"
lastfrom="$(grep -nE '^[[:space:]]*FROM[[:space:]]' "$TMP/df" | tail -1 | cut -d: -f1)"
if [ -n "$lastfrom" ]; then tail -n +"$lastfrom" "$TMP/df" > "$TMP/final"; else : > "$TMP/final"; fi
has() { grep -qE "$1" "$2"; }

base="$(grep -E ' AS runtime-base$' Dockerfile | head -1 | sed -E 's/^FROM ([^ ]+) .*/\1/')"
[[ "$base" =~ ^gcr\.io/distroless/cc-debian13:nonroot@sha256:[0-9a-f]{64}$ ]] || bad "harness: the root Dockerfile's runtime-base is a pinned distroless ref" "$base"
[ -n "$base" ] && grep -qxF "FROM $base" <(sed -E 's/^[[:space:]]*(FROM [^ ]+).*/\1/' "$TMP/final") \
  && ok "final stage FROM is the root Dockerfile's runtime-base ref@digest" || bad "final stage FROM is the root Dockerfile's runtime-base ref@digest" "want FROM $base"
# one digest across both files
[ -n "$base" ] && [ "$(grep -hoE 'gcr\.io/distroless/cc-debian13:nonroot@sha256:[0-9a-f]{64}' Dockerfile "$TMP/df" | sort -u | wc -l)" -eq 1 ] \
  && has 'distroless/cc-debian13:nonroot@sha256:' "$TMP/df" && ok "one nonroot distroless digest across both files" || bad "one nonroot distroless digest across both files"
has '^ARG FLAVOUR' "$TMP/df" && ok "ARG FLAVOUR" || bad "ARG FLAVOUR"
has '^ARG TARGETARCH' "$TMP/df" && ok "ARG TARGETARCH" || bad "ARG TARGETARCH"
has '^ARG RESTACT_RELEASE_VERSION' "$TMP/df" && has '^ARG RESTACT_BUILD_COMMIT' "$TMP/df" && ok "ARGs stage-images.sh passes (RESTACT_RELEASE_VERSION, RESTACT_BUILD_COMMIT)" || bad "ARGs stage-images.sh passes (RESTACT_RELEASE_VERSION, RESTACT_BUILD_COMMIT)"
has '^COPY .*--chmod=0?755 .*dist/\$\{?FLAVOUR\}?/linux-\$\{?TARGETARCH\}?/bin/restactd .*/usr/local/bin/restactd$' "$TMP/final" \
  && ok "COPY --chmod=0755 dist/\${FLAVOUR}/linux-\${TARGETARCH}/bin/restactd -> /usr/local/bin/restactd" || bad "COPY --chmod=0755 dist/\${FLAVOUR}/linux-\${TARGETARCH}/bin/restactd -> /usr/local/bin/restactd"
has '^COPY .*/usr/local/share/restactd/runners/?$' "$TMP/final" && has 'js_runner\.wasm|dist/runners' "$TMP/final" && has 'SHA256SUMS|dist/runners/?[ ]' "$TMP/final" \
  && ok "runners and SHA256SUMS land in /usr/local/share/restactd/runners/" || bad "runners and SHA256SUMS land in /usr/local/share/restactd/runners/"
has '^COPY .*--chown=65532:65532 .* /data/?$' "$TMP/final" && ok "/data owned by 65532 via COPY --chown" || bad "/data owned by 65532 via COPY --chown"
# every stage other than the final one runs on the build platform
nonfinal="$(head -n "$((${lastfrom:-1} - 1))" "$TMP/df" | grep -E '^[[:space:]]*FROM[[:space:]]' || true)"
if [ -f "$DF" ] && ! printf '%s\n' "$nonfinal" | grep -E '^[[:space:]]*FROM' | grep -vqE -- '--platform=\$\{?BUILDPLATFORM\}?'; then ok "every prep stage is FROM --platform=\$BUILDPLATFORM"; else bad "every prep stage is FROM --platform=\$BUILDPLATFORM"; fi
has '^USER 65532(:65532)?$' "$TMP/final" && ok "USER 65532" || bad "USER 65532"
has '^WORKDIR /$' "$TMP/final" && ok "WORKDIR /" || bad "WORKDIR /"
has '^VOLUME ' "$TMP/final" && has '^EXPOSE 8080' "$TMP/final" && ok "VOLUME and EXPOSE 8080" || bad "VOLUME and EXPOSE 8080"
has '^HEALTHCHECK .*CMD \["restactd", ?"healthcheck"\]$' "$TMP/final" && ok "HEALTHCHECK exec form [restactd healthcheck]" || bad "HEALTHCHECK exec form [restactd healthcheck]"
for k in source version revision licenses description; do
  has "org\.opencontainers\.image\.$k" "$TMP/final" && ok "OCI label $k" || bad "OCI label $k"
done
has 'org\.opencontainers\.image\.source[= ]+"?https://github\.com/restact/restactd' "$TMP/final" && ok "label source is the public repository" || bad "label source is the public repository"
has 'org\.opencontainers\.image\.licenses="Apache-2\.0"' "$TMP/final" && ok "label licenses is Apache-2.0" || bad "label licenses is Apache-2.0"
has '^COPY dist/\$\{?FLAVOUR\}?/linux-\$\{?TARGETARCH\}?/share/restactd/types/? /usr/local/share/restactd/types/?$' "$TMP/final" \
  && ok "the image carries the editor stubs at /usr/local/share/restactd/types/ from the staged flavour dir" || bad "the image carries the editor stubs at /usr/local/share/restactd/types/ from the staged flavour dir" "want COPY dist/\${FLAVOUR}/linux-\${TARGETARCH}/share/restactd/types/ /usr/local/share/restactd/types/"
has '^COPY LICENSE /usr/local/share/doc/restactd/LICENSE$' "$TMP/final" && ok "the image carries the licence text" || bad "the image carries the licence text"
has '^COPY dist/\$\{?FLAVOUR\}?/linux-\$\{?TARGETARCH\}?/THIRD-PARTY-LICENSES\.txt /usr/local/share/doc/restactd/(THIRD-PARTY-LICENSES\.txt)?$' "$TMP/final" \
  && ok "the image carries THIRD-PARTY-LICENSES.txt from the staged flavour dir, beside the licence" || bad "the image carries THIRD-PARTY-LICENSES.txt from the staged flavour dir, beside the licence" "want COPY dist/\${FLAVOUR}/linux-\${TARGETARCH}/THIRD-PARTY-LICENSES.txt /usr/local/share/doc/restactd/"
# The root (dev) Dockerfile carries the licence and the full-flavour notices for its own architecture.
grep -qF 'release/notices/restactd-full-$(uname -m)-unknown-linux-gnu.txt' Dockerfile && grep -qE '^COPY --from=prep /prep/doc/ /usr/local/share/doc/restactd/$' Dockerfile \
  && ok "the root Dockerfile copies LICENSE and the full notices (by uname -m) to /usr/local/share/doc/restactd/" || bad "the root Dockerfile copies LICENSE and the full notices (by uname -m) to /usr/local/share/doc/restactd/"
grep -qE 'cp LICENSE /prep/doc/LICENSE' Dockerfile && grep -qE '/prep/doc/THIRD-PARTY-LICENSES\.txt' Dockerfile && ok "the root Dockerfile names LICENSE and THIRD-PARTY-LICENSES.txt in the doc directory" || bad "the root Dockerfile names LICENSE and THIRD-PARTY-LICENSES.txt in the doc directory"
for arch in x86_64 aarch64; do [ -s "release/notices/restactd-full-$arch-unknown-linux-gnu.txt" ] && ok "the root Dockerfile's source file exists for $arch" || bad "the root Dockerfile's source file exists for $arch" "release/notices/restactd-full-$arch-unknown-linux-gnu.txt"; done
if [ -f "$DF" ] && ! grep -qE '(^|[ /"])(app|site|docs|spec|examples)(/|[ "]|$)' <(grep -E '^(COPY|ADD)' "$TMP/df"); then ok "no /app, site, docs, spec or examples"; else bad "no /app, site, docs, spec or examples"; fi
if [ -f "$DF" ] && ! has '^RUN ' "$TMP/final"; then ok "no RUN in the final stage (distroless has no shell)"; else bad "no RUN in the final stage (distroless has no shell)"; fi

# ======================================================================================================
# B. stage-images.sh
# ======================================================================================================
V=1.0.0
C=0123456789abcdef0123456789abcdef01234567
mkdir "$TMP/bin"
cat > "$TMP/bin/docker" <<'D'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$FAKE_LOG"
sha() { printf '%s' "$1" | sha256sum | cut -d' ' -f1; }
case "$1 $2" in
  "buildx create"|"buildx rm") exit 0 ;;
  "buildx build")
    dest=""; plat=""
    for a in "$@"; do case "$a" in type=oci,dest=*) dest="${a#type=oci,dest=}"; dest="${dest%%,*}" ;; esac; done
    while [ $# -gt 0 ]; do [ "$1" = --platform ] && plat="$2"; shift; done
    printf 'SDE %s\n' "${SOURCE_DATE_EPOCH:-unset}" >> "$FAKE_LOG"
    d="$(mktemp -d "${TMPDIR:-/tmp}/fake-oci.XXXXXX")"; mkdir -p "$d/blobs/sha256"
    ms=""
    for arch in amd64 arm64; do
      case "$plat" in *"linux/$arch"*) ;; *) continue ;; esac
      cfg="config-$arch"; cd_="$(sha "$cfg")"; printf '%s' "$cfg" > "$d/blobs/sha256/$cd_"
      m="{\"config\":{\"digest\":\"sha256:$cd_\"}}"; md="$(sha "$m")"; printf '%s' "$m" > "$d/blobs/sha256/$md"
      ms="$ms${ms:+,}{\"digest\":\"sha256:$md\",\"platform\":{\"os\":\"linux\",\"architecture\":\"$arch\"}}"
    done
    idx="{\"manifests\":[$ms]}"; idd="$(sha "$idx")"; printf '%s' "$idx" > "$d/blobs/sha256/$idd"
    printf '{"manifests":[{"mediaType":"application/vnd.oci.image.index.v1+json","digest":"sha256:%s"}]}\n' "$idd" > "$d/index.json"
    tar -cf "$dest" -C "$d" index.json blobs; rm -rf "$d"; exit 0 ;;
esac
case "$1" in
  load) exit 0 ;;
  inspect|image)
    # `docker image inspect ... --format {{.Id}} TAG` or `docker inspect ...`: the loaded image's config digest
    printf '%s\n' "${FAKE_IMAGE_ID:-sha256:$(sha config-amd64)}"; exit 0 ;;
  run) exit 0 ;;
esac
exit 0
D
chmod +x "$TMP/bin/docker"

setup() { # setup DIR : a scratch repo with every tarball, stub smoke scripts that record their arguments
  local d="$1" product triple n
  mkdir -p "$d/scripts/ci" "$d/dist/tarballs" "$d/dist/runners" "$d/release"
  cp scripts/release/stage-images.sh "$d/stage-images.sh"
  printf '#!/usr/bin/env bash\nprintf "%%s %%s\\n" "$(basename "$0")" "$*" >> "$FAKE_LOG"\nexit 0\n' > "$d/scripts/ci/image-structure.sh"
  cp "$d/scripts/ci/image-structure.sh" "$d/scripts/ci/image-boot-smoke.sh"
  chmod +x "$d"/scripts/ci/*.sh "$d/stage-images.sh"
  printf 'aa  js_runner.wasm\nbb  py_runner.wasm\n' > "$d/dist/runners/SHA256SUMS"
  for product in restactd restactd-full; do for triple in x86_64 aarch64; do
    n="$product-v$V-$triple-unknown-linux-gnu"
    mkdir -p "$TMP/mk/$n/bin"; echo bin > "$TMP/mk/$n/bin/restactd"; printf "notices\n" > "$TMP/mk/$n/THIRD-PARTY-LICENSES.txt"
    mkdir -p "$TMP/mk/$n/share/restactd/types/js" "$TMP/mk/$n/share/restactd/types/python"
    echo dts > "$TMP/mk/$n/share/restactd/types/js/restact.d.ts"; echo webdts > "$TMP/mk/$n/share/restactd/types/js/restact-web.d.ts"; echo pyi > "$TMP/mk/$n/share/restactd/types/python/restact.pyi"; echo builtins > "$TMP/mk/$n/share/restactd/types/python/__builtins__.pyi"
    tar -czf "$d/dist/tarballs/$n.tar.gz" -C "$TMP/mk" "$n"
  done; done
  (cd "$d" && git init -q . && git -c user.email=a@b -c user.name=n add -A && git -c user.email=a@b -c user.name=n commit -qm x)
}
stage() { # stage DIR [ENV=VAL...] : sets OUT ERR RC; the docker log is $TMP/log
  local d="$1"; shift
  : > "$TMP/log"
  OUT="$(cd "$d" && env PATH="$TMP/bin:$PATH" FAKE_LOG="$TMP/log" "$@" ./stage-images.sh "$V" "$C" 2>"$TMP/err")"; RC=$?
  ERR="$(cat "$TMP/err")"
}

S="$TMP/s"; setup "$S"
want_epoch="$(cd "$S" && git log -1 --format=%ct)"
stage "$S" X=1
[ "$RC" -eq 0 ] && ok "stage-images against the fakes: exit 0 (harness check)" || bad "stage-images against the fakes: exit 0 (harness check)" "rc=$RC $ERR"
n="$(grep -c '^buildx build' "$TMP/log")"
[ "$n" -eq 4 ] && ok "two flavours built twice each (intercept fired: $n buildx builds)" || bad "two flavours built twice each" "buildx builds seen: $n"
if [ "$n" -gt 0 ] && [ "$(grep '^SDE ' "$TMP/log" | sort -u)" = "SDE $want_epoch" ]; then ok "every build runs with SOURCE_DATE_EPOCH = the commit time"; else bad "every build runs with SOURCE_DATE_EPOCH = the commit time" "$(grep '^SDE ' "$TMP/log" | sort -u | tr '\n' ' ')"; fi
[ "$(grep -c '^buildx build.*rewrite-timestamp=true' "$TMP/log")" -eq 4 ] && ok "every build sets rewrite-timestamp=true" || bad "every build sets rewrite-timestamp=true"
[ "$(grep -c '^buildx build.*-f release/image.Dockerfile' "$TMP/log")" -eq 4 ] && ! grep -qE '^buildx build.*-f Dockerfile( |$)' "$TMP/log" && ok "builds release/image.Dockerfile, never the root Dockerfile" || bad "builds release/image.Dockerfile, never the root Dockerfile"
[ "$(grep -c '^buildx build.*--output type=oci' "$TMP/log")" -eq 4 ] && ok "every build outputs type=oci" || bad "every build outputs type=oci"
bl="$(grep -oE '^buildx build --builder [^ ]+' "$TMP/log" | awk '{print $4}' | sort -u | wc -l)"
cr="$(grep -E '^buildx create' "$TMP/log" | grep -oE -- '--name [^ ]+' | sort -u | wc -l)"
[ "$bl" -eq 4 ] && [ "$cr" -eq 4 ] && ok "four distinct fresh builders (a created, used and removed per build)" || bad "four distinct fresh builders" "builders used=$bl created=$cr"
sk="$(grep -E '^run ' "$TMP/log" | grep -oE '[a-z./-]*skopeo[^ ]*' | sort -u)"
if [ -n "$sk" ] && ! printf '%s\n' "$sk" | grep -vqE '^quay\.io/skopeo/stable:v[0-9]+\.[0-9]+\.[0-9]+-immutable@sha256:[0-9a-f]{64}$'; then ok "skopeo runs from a digest-pinned quay.io/skopeo/stable -immutable container"; else bad "skopeo runs from a digest-pinned quay.io/skopeo/stable -immutable container" "[$sk]"; fi
grep -qE '^(image )?inspect ' "$TMP/log" && ok "the loaded image's id is read back (docker image inspect)" || bad "the loaded image's id is read back (docker image inspect)" "no inspect call was made"
# the smoke tested THE ARCHIVE's image: a loaded image whose config digest differs is refused
stage "$S" FAKE_IMAGE_ID="sha256:$(printf 'x%.0s' {1..64} | tr x 0)"
if [ "$RC" -ne 0 ] && printf '%s' "$ERR" | grep -q 'stage-images:' && printf '%s' "$ERR" | grep -qi 'config\|digest'; then ok "a loaded image that is not the archive's amd64 image is refused"; else bad "a loaded image that is not the archive's amd64 image is refused" "rc=$RC out=[$OUT] err=[$ERR]"; fi
if ! grep -q '^image-boot-smoke.sh' "$TMP/log"; then ok "...and the boot smoke never ran on it"; else bad "...and the boot smoke never ran on it" "the smoke ran on an unverified image"; fi

# BuildKit is pinned: one BUILDKIT_IMAGE=moby/buildkit:vX.Y.Z@sha256:<index digest> in stage-images.sh, and every
# builder it creates is created from it (an unpinned `docker-container` builder floats on buildx-stable-1; PR-3 review I3).
bk="$(sed -n 's/^BUILDKIT_IMAGE=\(moby\/buildkit:v[0-9][0-9.]*@sha256:[0-9a-f]\{64\}\)$/\1/p' scripts/release/stage-images.sh)"
[ -n "$bk" ] && ok "stage-images.sh pins BUILDKIT_IMAGE to a version tag and an index digest" || bad "stage-images.sh pins BUILDKIT_IMAGE to a version tag and an index digest"
nb="$(grep -c 'buildx create' scripts/release/stage-images.sh)"; np="$(grep 'buildx create' scripts/release/stage-images.sh | grep -c -- '--driver-opt "image=$BUILDKIT_IMAGE"')"
[ "$nb" -gt 0 ] && [ "$nb" -eq "$np" ] && ok "every buildx create passes --driver-opt image=\$BUILDKIT_IMAGE" || bad "every buildx create passes --driver-opt image=\$BUILDKIT_IMAGE" "$np of $nb"
[ "$(grep -rhoE 'moby/buildkit:v[0-9.]+@sha256:[0-9a-f]{64}' scripts .github release Makefile 2>/dev/null | sort -u | wc -l)" -eq 1 ] && ok "one BuildKit ref and digest across the tree" || bad "one BuildKit ref and digest across the tree"

# ======================================================================================================
# C. push-images.sh
# ======================================================================================================
PD="$TMP/p"; mkdir -p "$PD/images" "$PD/home/.docker"
: > "$PD/images/a-slim.tar"; : > "$PD/images/a-full.tar"; echo '{}' > "$PD/home/.docker/config.json"
cat > "$TMP/bin/docker-push" <<'D'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$FAKE_LOG"
exit 0
D
mkdir "$TMP/pbin"; cp "$TMP/bin/docker-push" "$TMP/pbin/docker"; chmod +x "$TMP/pbin/docker"
push() { # push VERSION PRERELEASE : sets RC ERR; docker log in $TMP/plog
  : > "$TMP/plog"
  ERR="$(env PATH="$TMP/pbin:$PATH" FAKE_LOG="$TMP/plog" HOME="$PD/home" REGISTRY_TOKEN=t ACTOR=chris scripts/release/push-images.sh "$PD/images" "$1" "$2" 2>&1 >/dev/null)"; RC=$?
}
tags() { grep -E '^run ' "$TMP/plog" | grep -oE 'docker://ghcr\.io/restact/restactd:[^ ]+' | sed 's/.*restactd://' | sort | tr '\n' ' '; }
push 0.1.0 false
good_ok=0
[ "$RC" -eq 0 ] && good_ok=1
[ "$RC" -eq 0 ] && ok "push-images with a plain login as ACTOR: exit 0" || bad "push-images with a plain login as ACTOR: exit 0" "rc=$RC $ERR"
for a in chris 'github-actions[bot]' 'a.b_c-d'; do
  : > "$TMP/plog"; env PATH="$TMP/pbin:$PATH" FAKE_LOG="$TMP/plog" HOME="$PD/home" REGISTRY_TOKEN=t ACTOR="$a" scripts/release/push-images.sh "$PD/images" 0.1.0 false >/dev/null 2>&1 \
    && ok "ACTOR $a is accepted" || bad "ACTOR $a is accepted"
done
for a in 'a b' 'a;b' '$(x)' 'a"b' ''; do
  : > "$TMP/plog"; env PATH="$TMP/pbin:$PATH" FAKE_LOG="$TMP/plog" HOME="$PD/home" REGISTRY_TOKEN=t ACTOR="$a" scripts/release/push-images.sh "$PD/images" 0.1.0 false >/dev/null 2>&1; r=$?
  # refused: non-zero and no skopeo run (a docker login call is not a push)
  [ "$r" -ne 0 ] && [ -z "$(tags)" ] && ok "ACTOR [$a] is refused, nothing pushed" || bad "ACTOR [$a] is refused, nothing pushed" "rc=$r"
done
push 0.1.0 false   # the refusal loop above left the log empty: re-run the good push whose tags are asserted next
t="$(tags)"; want="0.1 0.1-full 0.1.0 0.1.0-full full latest "
[ "$t" = "$want" ] && ok "final release tags: X.Y.Z, X.Y, latest; X.Y.Z-full, X.Y-full, full" || bad "final release tags" "got [$t]"
[ "$(grep -E '^run ' "$TMP/plog" | grep -c -- 'copy --all --preserve-digests')" -eq 6 ] && ok "every push is skopeo copy --all --preserve-digests" || bad "every push is skopeo copy --all --preserve-digests"
grep -E '^run ' "$TMP/plog" | grep -qE 'quay\.io/skopeo/stable:v[0-9]+\.[0-9]+\.[0-9]+-immutable@sha256:[0-9a-f]{64}' && ! grep -E '^run ' "$TMP/plog" | grep -vqE 'quay\.io/skopeo/stable:v[0-9]+\.[0-9]+\.[0-9]+-immutable@sha256:[0-9a-f]{64}' && ok "skopeo runs from a digest-pinned -immutable container" || bad "skopeo runs from a digest-pinned -immutable container"
grep -E '^run ' "$TMP/plog" | grep -q 'oci-archive:/w/a-slim.tar docker://ghcr.io/restact/restactd:latest' && grep -E '^run ' "$TMP/plog" | grep -q 'oci-archive:/w/a-full.tar docker://ghcr.io/restact/restactd:full' && ok "slim tags come from a-slim.tar, full tags from a-full.tar" || bad "slim tags come from a-slim.tar, full tags from a-full.tar"
push 0.1.0-rc.1 true
t="$(tags)"
[ "$RC" -eq 0 ] && [ "$t" = "0.1.0-rc.1 0.1.0-rc.1-full " ] && ok "a release candidate gets only X.Y.Z-rc.N and X.Y.Z-rc.N-full" || bad "a release candidate gets only X.Y.Z-rc.N and X.Y.Z-rc.N-full" "rc=$RC got [$t]"
for case_ in "1 false" "1.0 false" "1 true" "0.1.0-rc.1 false" "0.1.0 true" "0.1.0-rc false"; do
  set -- $case_; push "$1" "$2"
  if [ "$good_ok" -eq 1 ] && [ "$RC" -ne 0 ] && [ -z "$(tags)" ]; then ok "refused, nothing pushed: version $1 with PRERELEASE=$2"; else bad "refused, nothing pushed: version $1 with PRERELEASE=$2" "rc=$RC pushed [$(tags)] (needs the plain-login push to pass first)"; fi
done
# (No separate "never a bare-major tag" row: the exact tag-set rows above are the guard, and a refused push proves nothing about tags.)

# ======================================================================================================
# D. pins and the workflow
# ======================================================================================================
[ -f "$DF" ] && scripts/ci/check-image-pins.sh >/dev/null 2>&1 && ok "check-image-pins is clean with release/image.Dockerfile present" || bad "check-image-pins is clean with release/image.Dockerfile present" "(needs the file)"
mkdir -p "$TMP/pins/release"
printf 'FROM debian:13\n' > "$TMP/pins/release/image.Dockerfile"
scripts/ci/check-image-pins.sh "$TMP/pins" 2>&1 | grep -q 'release/image.Dockerfile:1' && ok "check-image-pins scans release/image.Dockerfile (an unpinned FROM is reported)" || bad "check-image-pins scans release/image.Dockerfile"
python3 -I - <<'PY' >/dev/null 2>&1 && ok "dependabot docker ecosystem covers /release" || bad "dependabot docker ecosystem covers /release"
import re, sys
t = open('.github/dependabot.yml').read()
b = t.split('package-ecosystem: "docker"')[1].split('package-ecosystem:')[0]
sys.exit(0 if '"/release"' in b else 1)
PY
if grep -q 'stage-images.sh' .github/workflows/release.yml && ! grep -qE 'docker (buildx )?build|-f Dockerfile' .github/workflows/release.yml; then ok "release.yml builds images only through stage-images.sh, never the root Dockerfile"; else bad "release.yml builds images only through stage-images.sh, never the root Dockerfile"; fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
