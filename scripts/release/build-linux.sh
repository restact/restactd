#!/usr/bin/env bash
# Build the Linux release binaries inside the pinned manylinux_2_28 container (release.md 16.1; stage `linux-<arch>`
# of release/build.Dockerfile) and check the glibc floor. The source is mounted read-only; build products and
# the cargo cache live under DIR (default ~/.cache/restact-release/<checkout hash>, outside the tree so the repo
# scanners never see the registry sources), so a re-run is incremental.
#   build-linux.sh --out DIR --runners DIR [--commit HEX] [--release-version X.Y.Z] [--work DIR] [--arch x86_64|aarch64]
# The arch defaults to the host's (`uname -m`); it must equal it, since there are no cross builds (aarch64 builds natively on arm64). Writes restactd, restactd-full, restact, restact-conformance to --out.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
arch=""; out=""; runners=""; commit=""; relver=""; work="${RESTACT_RELEASE_WORK:-${XDG_CACHE_HOME:-$HOME/.cache}/restact-release/$(printf '%s' "$ROOT" | cksum | cut -d' ' -f1)}"
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || { echo "usage: build-linux.sh --out DIR --runners DIR [--commit HEX] [--release-version X.Y.Z] [--work DIR] [--arch x86_64|aarch64]" >&2; exit 2; }
  case "$1" in --out) out="$2" ;; --runners) runners="$2" ;; --commit) commit="$2" ;; --release-version) relver="$2" ;; --work) work="$2" ;; --arch) arch="$2" ;;
    *) echo "build-linux.sh: unknown argument $1" >&2; exit 2 ;; esac
  shift 2
done
[ -n "$out" ] && [ -n "$runners" ] || { echo "usage: build-linux.sh --out DIR --runners DIR [--commit HEX] [--release-version X.Y.Z] [--work DIR] [--arch x86_64|aarch64]" >&2; exit 2; }
host="$(uname -m)"; [ "$host" != arm64 ] || host=aarch64
case "$host" in x86_64) plat=linux/amd64 ;; aarch64) plat=linux/arm64 ;;
  *) echo "build-linux.sh: unsupported build host arch $host" >&2; exit 2 ;; esac
[ -n "$arch" ] || arch="$host"
[ "$arch" = "$host" ] || { echo "build-linux.sh: --arch $arch differs from the host's $host; release binaries are built natively, never cross" >&2; exit 2; }
mkdir -p "$out" "$work/target" "$work/cargo" "$work/home"
out="$(cd "$out" && pwd)"; runners="$(cd "$runners" && pwd)"; work="$(cd "$work" && pwd)"
echo "==> docker build (stage linux-$arch, $plat)"
# Run by image id, not a fixed tag: concurrent checkouts must not race on a shared local name.
img="$(DOCKER_BUILDKIT=1 docker build -q --platform "$plat" --file "$ROOT/release/build.Dockerfile" --target "linux-$arch" "$ROOT/release")"
args=(--out /out --runners /runners)
[ -z "$commit" ] || args+=(--commit "$commit")
[ -z "$relver" ] || args+=(--release-version "$relver")
docker run --rm --platform $plat --user "$(id -u):$(id -g)" \
  -v "$ROOT:/src:ro" -v "$out:/out" -v "$runners:/runners:ro" -v "$work/target:/work/target" -v "$work/cargo:/work/cargo" -v "$work/home:/work/home" \
  -e HOME=/work/home -e CARGO_HOME=/work/cargo -e CARGO_TARGET_DIR=/work/target -e CARGO_TERM_COLOR=never \
  -w /src "$img" bash -c '
    set -euo pipefail
    # The repo pins its channel and a wasm target in rust-toolchain.toml; use the one toolchain in the image and add nothing.
    export RUSTUP_TOOLCHAIN="$(rustup toolchain list | head -1 | cut -d" " -f1)"
    exec /src/scripts/release/build-binaries.sh "$@"' _ "${args[@]}"
bash "$ROOT/scripts/release/check-glibc-floor.sh" "$out/restactd" "$out/restactd-full" "$out/restact" "$out/restact-conformance"
