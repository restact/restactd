#!/usr/bin/env bash
# The release asset set and its checksums (restact#485 T11, r1 review).
#
#   checksums.sh [--x86-only] ASSETS_DIR VERSION      VERSION is X.Y.Z[-pre], no leading v
#
# Derives the EXACT expected asset set from VERSION and the three targets, refuses an extra file, a
# missing file or a subdirectory (naming the offender), and only then writes ASSETS_DIR/checksums.txt:
# `sha256sum` format, bare names, C-locale byte order, not listing itself. For v<VERSION> the set is
#   restactd-v<V>-<T>.tar.gz  restactd-full-v<V>-<T>.tar.gz  restact-v<V>-<T>.tar.gz
#   restact-conformance-v<V>-<T>.tar.gz     for the three targets (x86_64-unknown-linux-gnu,
#                                           aarch64-unknown-linux-gnu, aarch64-apple-darwin)
#   restactd-runners-v<V>.tar.gz            (packed once, by package.sh --product restactd-runners)
#   restactd-docs-v<V>.tar.gz               the built docs site, and its .sha256 beside it
#   restactd-docs-v<V>.tar.gz.sha256        (the release workflow's docs job, docs-tarball.sh)
#   <P>-v<V>.cdx.json                       the SBOM of each archive product above and of js-runner, py-runner and
#                                           wasm-runner (the sbom job, sbom.sh)
# --x86-only expects the x86_64 linux archives and the runners only, not the docs files or the SBOMs (those jobs are skipped there): the private repository's dry run,
# where the aarch64 and macOS legs are skipped. A checksums.txt from an earlier run is replaced.
# Failure: exit 1, `checksums: <reason>` on stderr, no checksums.txt written. Usage: exit 2.
set -u
export LC_ALL=C

die() { printf 'checksums: %s\n' "$*" >&2; exit 1; }
usage() { printf 'usage: checksums.sh [--x86-only] ASSETS_DIR VERSION\n' >&2; exit 2; }

TARGETS="x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin" DOCS=1
if [ "${1:-}" = --x86-only ]; then TARGETS="x86_64-unknown-linux-gnu" DOCS=0; shift; fi
[ $# -eq 2 ] || usage
DIR="$1" VERSION="$2"

NUM='(0|[1-9][0-9]*)'
PREID='(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)'
VER_RE="^${NUM}\\.${NUM}\\.${NUM}(-${PREID}(\\.${PREID})*)?\$"
case "$VERSION" in *[![:print:]]*) die "the version is not a version" ;; esac
[[ "$VERSION" =~ $VER_RE ]] || die "the version is not a valid X.Y.Z[-pre] (no v prefix)"
[ -d "$DIR" ] || die "the assets directory $DIR does not exist"

WANT="$(
  printf 'restactd-runners-v%s.tar.gz\n' "$VERSION"
  if [ "$DOCS" = 1 ]; then printf 'restactd-docs-v%s.tar.gz\nrestactd-docs-v%s.tar.gz.sha256\n' "$VERSION" "$VERSION"
    for p in restactd restactd-full restact restact-conformance js-runner py-runner wasm-runner; do printf '%s-v%s.cdx.json\n' "$p" "$VERSION"; done
  fi
  for t in $TARGETS; do
    for p in restactd restactd-full restact restact-conformance; do printf '%s-v%s-%s.tar.gz\n' "$p" "$VERSION" "$t"; done
  done
)"
WANT="$(printf '%s\n' "$WANT" | sort)"

HAVE="$(cd "$DIR" && find . -mindepth 1 -maxdepth 1 ! -name checksums.txt -printf '%f\n' | sort)"
[ ! -d "$DIR/checksums.txt" ] || die "checksums.txt is a directory"

extra="$(comm -13 <(printf '%s\n' "$WANT") <(printf '%s\n' "$HAVE") | sed '/^$/d')"
missing="$(comm -23 <(printf '%s\n' "$WANT") <(printf '%s\n' "$HAVE") | sed '/^$/d')"
[ -z "$extra" ] || die "unexpected file(s) in $DIR: $(printf '%s' "$extra" | tr '\n' ' ')"
[ -z "$missing" ] || die "missing file(s) in $DIR: $(printf '%s' "$missing" | tr '\n' ' ')"
while IFS= read -r n; do
  [ -f "$DIR/$n" ] && [ ! -L "$DIR/$n" ] || die "$n is not a regular file"
done <<<"$WANT"

TMPF="$(mktemp "${TMPDIR:-/tmp}/checksums.XXXXXX")" || die "cannot create a temporary file"
trap 'rm -f "$TMPF"' EXIT
(cd "$DIR" && printf '%s\n' "$WANT" | xargs sha256sum --) > "$TMPF" || die "sha256sum failed"
mv "$TMPF" "$DIR/checksums.txt" || die "cannot write $DIR/checksums.txt"
chmod 644 "$DIR/checksums.txt"
