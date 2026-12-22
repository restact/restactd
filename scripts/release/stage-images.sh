#!/usr/bin/env bash
# Stage and build the two release images, twice each, compare, and smoke (restact#485 T11, #525 ruling).
#
#   stage-images.sh VERSION COMMIT [--amd64-only]
#
# Run from the repository root with the release tarballs in dist/tarballs and the runner components in
# dist/runners. Lays the binaries out as release/image.Dockerfile expects (dist/<flavour>/linux-<arch>/
# bin/restactd, THIRD-PARTY-LICENSES.txt and share/restactd/types/), builds each flavour (slim, full) twice with a fresh builder, requires a byte-identical
# OCI index, then smokes the amd64 image taken from the very archive publish pushes. Leaves
# a-<flavour>.tar (the archive to publish) and b-<flavour>.tar in the current directory.
# stdout carries only `slim=<digest>` and `full=<digest>` (the GITHUB_OUTPUT lines); everything else
# goes to stderr. --amd64-only builds linux/amd64 only (the private repository's dry run) and is the
# only mode in which the arm64 tarballs may be absent; any other missing tarball is refused, before
# any docker call.
# Failure: non-zero exit, `stage-images: <reason>` on stderr. Usage: exit 2.
set -u
export LC_ALL=C

die() { printf 'stage-images: %s\n' "$*" >&2; exit 1; }
[ $# -ge 2 ] || { printf 'usage: stage-images.sh VERSION COMMIT [--amd64-only]\n' >&2; exit 2; }
VERSION="$1" COMMIT="$2"
PLATFORMS=linux/amd64,linux/arm64
ARCHES="amd64:x86_64 arm64:aarch64"
case "${3:-}" in
  "") ;;
  --amd64-only) PLATFORMS=linux/amd64; ARCHES="amd64:x86_64" ;;
  *) printf 'usage: stage-images.sh VERSION COMMIT [--amd64-only]\n' >&2; exit 2 ;;
esac
[[ "$VERSION" =~ ^[0-9A-Za-z.-]+$ ]] || die "the version is not a version"
[[ "$COMMIT" =~ ^[0-9a-f]{40}$ ]] || die "the commit is not a full sha"
# BuildKit itself is pinned: a `docker-container` builder otherwise pulls moby/buildkit:buildx-stable-1, which floats.
# The digest is the multi-platform index's. The setup-buildx step in release.yml carries the same ref.
BUILDKIT_IMAGE=moby/buildkit:v0.35.2@sha256:806a47f64ca083ba5729962932a9a5221cce2caf09948e20e671161835091f0c
# The -immutable tag is never overwritten upstream; a plain version tag is rebuilt daily and its old digest stops resolving.
SKOPEO=quay.io/skopeo/stable:v1.25.1-immutable@sha256:497c4983a5dd1bfb85d953edabb534f6d34ddee7db19871d45a3f8eff0173281

exec 3>&1 1>&2   # fd 3 is the real stdout; every command below writes to stderr

# Builder names carry the pid, so concurrent runs on one daemon never share one; whatever this run created is removed on exit.
BUILDERS=""
cleanup() { for b in $BUILDERS; do docker buildx rm "$b" >/dev/null 2>&1 || true; done; BUILDERS=""; }
trap cleanup EXIT
new_builder() { # new_builder NAME : a fresh docker-container builder from the pinned BuildKit image
  docker buildx create --name "$1" --driver docker-container --driver-opt "image=$BUILDKIT_IMAGE" >/dev/null || die "buildx create failed"
  BUILDERS="$BUILDERS $1"
}
drop_builder() { docker buildx rm "$1" >/dev/null 2>&1 || true; BUILDERS="${BUILDERS/ $1/}"; }

# Every tarball this run needs must exist before anything is unpacked or built.
for product in restactd restactd-full; do
  for arch in $ARCHES; do
    tarball="dist/tarballs/${product}-v${VERSION}-${arch#*:}-unknown-linux-gnu.tar.gz"
    [ -f "$tarball" ] || die "missing $tarball"
  done
done

# Lay the binaries, the third-party notices and the editor type stubs out as release/image.Dockerfile copies them.
for pair in slim:restactd full:restactd-full; do
  flavour="${pair%%:*}" product="${pair#*:}"
  for arch in $ARCHES; do
    goarch="${arch%%:*}" triple="${arch#*:}-unknown-linux-gnu"
    tarball="dist/tarballs/${product}-v${VERSION}-${triple}.tar.gz"
    dest="dist/${flavour}/linux-${goarch}"
    mkdir -p "$dest" || die "cannot create $dest"
    tar -xzf "$tarball" -C "$dest" --strip-components=1 "${product}-v${VERSION}-${triple}/bin/restactd" || die "cannot unpack $tarball"
    tar -xzf "$tarball" -C "$dest" --strip-components=1 "${product}-v${VERSION}-${triple}/THIRD-PARTY-LICENSES.txt" 2>/dev/null \
      && [ -s "$dest/THIRD-PARTY-LICENSES.txt" ] || die "$tarball carries no THIRD-PARTY-LICENSES.txt"
    rm -rf "$dest/share/restactd/types"
    tar -xzf "$tarball" -C "$dest" --strip-components=1 "${product}-v${VERSION}-${triple}/share/restactd/types" 2>/dev/null || die "$tarball carries no share/restactd/types"
    for stub in js/restact.d.ts js/restact-web.d.ts python/restact.pyi python/__builtins__.pyi; do
      [ -s "$dest/share/restactd/types/$stub" ] || die "$tarball carries no share/restactd/types/$stub"
    done
  done
done

# The image keeps the staged files' modes (release/image.Dockerfile): make them what the image wants.
find dist/runners -type f -exec chmod 0644 {} + || die "cannot set the runner modes"
find dist/slim dist/full -name restactd -type f -exec chmod 0755 {} + || die "cannot set the binary mode"
find dist/slim dist/full -name THIRD-PARTY-LICENSES.txt -type f -exec chmod 0644 {} + || die "cannot set the notices mode"
find dist/slim dist/full -path '*/share/restactd/types' -type d -exec chmod 0755 {} + || die "cannot set the types directory mode"
find dist/slim dist/full -path '*/share/restactd/types/*' -type d -exec chmod 0755 {} + || die "cannot set the types directory mode"
find dist/slim dist/full -path '*/share/restactd/types/*' -type f -exec chmod 0644 {} + || die "cannot set the types file mode"

SOURCE_DATE_EPOCH="$(git log -1 --format=%ct)" || die "cannot read the commit time"
export SOURCE_DATE_EPOCH
js_sha="$(awk '$2 == "js_runner.wasm" { print $1 }' dist/runners/SHA256SUMS)"
py_sha="$(awk '$2 == "py_runner.wasm" { print $1 }' dist/runners/SHA256SUMS)"
[ -n "$js_sha" ] && [ -n "$py_sha" ] || die "dist/runners/SHA256SUMS lacks a runner hash"

# archive_amd64_config TAR : the config digest of the archive's linux/amd64 image manifest.
archive_amd64_config() {
  local tar="$1" top blob
  top="$(tar -xOf "$tar" index.json | jq -r '.manifests[0].digest')" || return 1
  blob="$(tar -xOf "$tar" "blobs/sha256/${top#sha256:}")" || return 1
  if printf '%s' "$blob" | jq -e 'has("manifests")' >/dev/null; then
    top="$(printf '%s' "$blob" | jq -r '[.manifests[] | select(.platform.architecture == "amd64" and .platform.os == "linux")][0].digest')" || return 1
    blob="$(tar -xOf "$tar" "blobs/sha256/${top#sha256:}")" || return 1
  fi
  printf '%s' "$blob" | jq -er '.config.digest'
}

for flavour in slim full; do
  common=(-f release/image.Dockerfile --build-arg "FLAVOUR=$flavour" --build-arg "RESTACT_RELEASE_VERSION=$VERSION"
          --build-arg "RESTACT_BUILD_COMMIT=$COMMIT" --platform "$PLATFORMS" --sbom=false --provenance=false)
  ba="rel-a-$flavour-$$" bb="rel-b-$flavour-$$"
  new_builder "$ba"
  docker buildx build --builder "$ba" "${common[@]}" --output "type=oci,dest=a-$flavour.tar,rewrite-timestamp=true" . || die "the first $flavour build failed"
  drop_builder "$ba"
  new_builder "$bb"
  docker buildx build --builder "$bb" "${common[@]}" --output "type=oci,dest=b-$flavour.tar,rewrite-timestamp=true" . || die "the second $flavour build failed"
  drop_builder "$bb"
  # Byte-identical OCI index, hence identical per-platform manifest digests.
  cmp <(tar -xOf "a-$flavour.tar" index.json) <(tar -xOf "b-$flavour.tar" index.json) || die "the two $flavour builds differ"
  digest="$(tar -xOf "a-$flavour.tar" index.json | jq -r '.manifests[0].digest')"
  [[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || die "no index digest for $flavour"
  printf '%s=%s\n' "$flavour" "$digest" >&3
  # Smoke the amd64 image taken from the very archive that publish pushes.
  rm -f "$flavour-amd64.tar"
  docker run --rm -u "$(id -u):$(id -g)" -v "$PWD:/w" "$SKOPEO" copy --override-arch amd64 "oci-archive:/w/a-$flavour.tar" "docker-archive:/w/$flavour-amd64.tar:restactd:release-$flavour" || die "cannot convert the $flavour archive"
  docker load -i "$flavour-amd64.tar" || die "cannot load the $flavour image"
  # The smoke must test the archive's bytes: the loaded image's config digest is the archive's amd64 one.
  want="$(archive_amd64_config "a-$flavour.tar")" || die "cannot read the amd64 config digest of a-$flavour.tar"
  got="$(docker image inspect --format '{{.Id}}' "restactd:release-$flavour")" || die "cannot inspect restactd:release-$flavour"
  if [ "$got" != "$want" ]; then
    # With the containerd image store the Id is a manifest digest the daemon made, not the config digest:
    # read the loaded image's config digest out of `docker save` (an OCI layout there) instead.
    docker save -o "$flavour-loaded.tar" "restactd:release-$flavour" || die "cannot save the loaded $flavour image"
    got="$(archive_amd64_config "$flavour-loaded.tar" 2>/dev/null)" || got="unreadable ($got)"
    rm -f "$flavour-loaded.tar"
  fi
  [ "$got" = "$want" ] || die "the loaded $flavour image is not the archive's amd64 image (config digest $got, archive $want)"
  scripts/ci/image-structure.sh --release "restactd:release-$flavour" || die "the $flavour image fails the structure check"
  scripts/ci/image-boot-smoke.sh --release "$flavour" --version "$VERSION" --commit "$COMMIT" --js-sha "$js_sha" --py-sha "$py_sha" "restactd:release-$flavour" || die "the $flavour image fails the boot smoke"
done
