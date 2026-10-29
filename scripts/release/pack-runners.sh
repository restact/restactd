#!/usr/bin/env bash
# Pack the two runner components into the release's runners tarball, once (restact#485 T11).
#
#   pack-runners.sh RUNNERS_DIR ASSETS_DIR VERSION      VERSION is X.Y.Z[-pre], no leading v
#
# RUNNERS_DIR is build-runners.sh's output (js_runner.wasm, py_runner.wasm, SHA256SUMS). Writes
# ASSETS_DIR/restactd-runners-v<VERSION>.tar.gz, which unpacks to restactd-runners-v<VERSION>/.
# Deterministic whatever the umask: sorted names, modes go-w,a+rX, owner 0/0, zero mtime, no gzip header name or time.
# Failure: exit 1, `pack-runners: <reason>` on stderr. Usage: exit 2.
set -euo pipefail
export LC_ALL=C

die() { printf 'pack-runners: %s\n' "$*" >&2; exit 1; }
[ $# -eq 3 ] || { printf 'usage: pack-runners.sh RUNNERS_DIR ASSETS_DIR VERSION\n' >&2; exit 2; }
SRC="$1" OUT="$2" VERSION="$3"

NUM='(0|[1-9][0-9]*)'
PREID='(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)'
[[ "$VERSION" =~ ^${NUM}\.${NUM}\.${NUM}(-${PREID}(\.${PREID})*)?$ ]] || die "the version is not a valid X.Y.Z[-pre]"
for f in js_runner.wasm py_runner.wasm SHA256SUMS; do
  [ -f "$SRC/$f" ] || die "$SRC/$f is missing"
  [ -s "$SRC/$f" ] || die "$SRC/$f is empty"
done
mkdir -p "$OUT" || die "cannot create $OUT"

NAME="restactd-runners-v$VERSION"
# Staged inside OUT so the final mv is a rename on one filesystem.
STAGE="$(mktemp -d "$OUT/.pack-runners.XXXXXX")" || die "cannot create a temporary directory"
trap 'rm -rf "$STAGE"' EXIT
mkdir "$STAGE/$NAME" || die "cannot create $STAGE/$NAME"
cp -- "$SRC/js_runner.wasm" "$SRC/py_runner.wasm" "$SRC/SHA256SUMS" "$STAGE/$NAME/" || die "cannot copy the runner files"
# Written beside the final name and moved into place only when tar and gzip both succeeded.
tar --sort=name --mode=go-w,a+rX --owner=0 --group=0 --numeric-owner --mtime=@0 -C "$STAGE" -cf "$STAGE/$NAME.tar" "$NAME" || die "tar failed"
gzip -n < "$STAGE/$NAME.tar" > "$STAGE/$NAME.tar.gz" || die "gzip failed"
[ -s "$STAGE/$NAME.tar.gz" ] || die "the tarball is empty"
mv -- "$STAGE/$NAME.tar.gz" "$OUT/$NAME.tar.gz" || die "cannot write $OUT/$NAME.tar.gz"
