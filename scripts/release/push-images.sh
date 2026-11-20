#!/usr/bin/env bash
# Push the two release images to GHCR from the verified OCI archives (restact#485 T11).
#
#   push-images.sh IMAGES_DIR VERSION PRERELEASE
#
# IMAGES_DIR holds a-slim.tar and a-full.tar (stage-images.sh's archives). Needs REGISTRY_TOKEN and
# ACTOR in the environment (never on the command line). Tags, per flavour:
#   slim  <V>, and for a final release <MAJOR.MINOR> and latest
#   full  <V>-full, and for a final release <MAJOR.MINOR>-full and full
# The copy is `skopeo copy --all --preserve-digests`, so the pushed digest equals the archive's.
# Failure: non-zero exit, `push-images: <reason>` on stderr. Usage: exit 2.
set -u
export LC_ALL=C

die() { printf 'push-images: %s\n' "$*" >&2; exit 1; }
[ $# -eq 3 ] || { printf 'usage: push-images.sh IMAGES_DIR VERSION PRERELEASE\n' >&2; exit 2; }
DIR="$1" VERSION="$2" PRERELEASE="$3"
case "$PRERELEASE" in
  false) [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "a final release version is X.Y.Z, not $VERSION" ;;
  true) [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+-rc\.[0-9]+$ ]] || die "a release candidate version is X.Y.Z-rc.N, not $VERSION" ;;
  *) die "PRERELEASE must be true or false" ;;
esac
[ -n "${REGISTRY_TOKEN:-}" ] && [ -n "${ACTOR:-}" ] || die "REGISTRY_TOKEN and ACTOR must be set"
[[ "$ACTOR" =~ ^[]A-Za-z0-9_.[-]+$ ]] || die "ACTOR is not a login"
# The -immutable tag is never overwritten upstream; a plain version tag is rebuilt daily and its old digest stops resolving.
SKOPEO=quay.io/skopeo/stable:v1.25.1-immutable@sha256:497c4983a5dd1bfb85d953edabb534f6d34ddee7db19871d45a3f8eff0173281
REPO=ghcr.io/stackumi/restactd
DIR="$(cd "$DIR" 2>/dev/null && pwd)" || die "the images directory does not exist"
for f in a-slim.tar a-full.tar; do [ -f "$DIR/$f" ] || die "$DIR/$f is missing"; done

printf '%s' "$REGISTRY_TOKEN" | docker login ghcr.io -u "$ACTOR" --password-stdin >/dev/null || die "docker login failed"
mm="${VERSION%%-*}"; mm="${mm%.*}"
for flavour in slim full; do
  sfx=""; [ "$flavour" = slim ] || sfx="-$flavour"
  tags=("$VERSION$sfx")
  if [ "$PRERELEASE" != true ]; then tags+=("$mm$sfx" "${flavour/slim/latest}"); fi
  for tag in "${tags[@]}"; do
    docker run --rm -v "$DIR:/w:ro" -v "$HOME/.docker/config.json:/auth.json:ro" "$SKOPEO" \
      copy --all --preserve-digests --dest-authfile /auth.json "oci-archive:/w/a-$flavour.tar" "docker://$REPO:$tag" >&2 || die "pushing $REPO:$tag failed"
  done
done
