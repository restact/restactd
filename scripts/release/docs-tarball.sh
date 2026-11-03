#!/usr/bin/env bash
# Pack the built docs site into the deterministic release asset restactd-docs-<tag>.tar.gz (restact#901).
#   docs-tarball.sh --version vX.Y.Z[-pre] --dist DIR --out DIR [--mtime EPOCH]
# DIR is docs-site/dist, built by `make docs-site-check` with DOCS_SITE=https://restact.org and
# DOCS_BASE=/docs. Writes OUT/restactd-docs-<version>.tar.gz, holding the site under the single top
# directory restactd-docs-<version>/, and OUT/restactd-docs-<version>.tar.gz.sha256 beside it in
# `sha256sum` format (`<64 hex>  <name>`). restact-site downloads both and runs `pnpm sync:docs`.
# The archive is byte-identical for identical contents: sorted entries, owner 0/0, one mtime, modes
# 0755 (directories) and 0644 (files), no pax headers, a gzip header with no name or time. It is packed
# with Python's tarfile (run as `python3 -I`), as package.sh does. --mtime defaults to
# SOURCE_DATE_EPOCH, else the HEAD commit time.
# Refused, exit 1 with `docs-tarball: <reason>` on stderr and nothing left in OUT: DIR missing or empty,
# no index.html or non-empty 404.html at its top (restact-site refuses a dist without them), any symlink
# or other non-regular entry (FIFO, socket, device) under it, an unreadable directory, a malformed version or mtime. Usage errors exit 2.
set -u
export LC_ALL=C

die() { printf 'docs-tarball: %s\n' "$*" >&2; exit 1; }
usage() { printf 'usage: docs-tarball.sh --version vX.Y.Z[-pre] --dist DIR --out DIR [--mtime EPOCH]\n' >&2; exit 2; }

version="" dist="" out="" mtime="" have_v=0 have_d=0 have_o=0
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || usage
  case "$1" in
    --version) version="$2"; have_v=1 ;;
    --dist) dist="$2"; have_d=1 ;;
    --out) out="$2"; have_o=1 ;;
    --mtime) mtime="$2" ;;
    *) usage ;;
  esac
  shift 2
done
[ "$have_v" = 1 ] && [ "$have_d" = 1 ] && [ "$have_o" = 1 ] || usage

NUM='(0|[1-9][0-9]*)'
PREID='(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)'
VER_RE="^v${NUM}\\.${NUM}\\.${NUM}(-${PREID}(\\.${PREID})*)?\$"
case "$version" in *[![:print:]]*) die "the version is not a valid vX.Y.Z[-pre]" ;; esac
[[ "$version" =~ $VER_RE ]] || die "the version is not a valid vX.Y.Z[-pre]"

if [ -z "$mtime" ]; then
  mtime="${SOURCE_DATE_EPOCH:-$(git -C "$(dirname "$0")" log -1 --format=%ct 2>/dev/null || true)}"
fi
case "$mtime" in ''|*[!0-9]*) die "no usable --mtime (set --mtime or SOURCE_DATE_EPOCH)" ;; esac

[ -d "$dist" ] && [ ! -L "$dist" ] || die "the dist directory $dist does not exist"
[ -n "$(ls -A "$dist")" ] || die "the dist directory $dist is empty"
[ -f "$dist/index.html" ] || die "the dist directory has no index.html at its top"
[ -s "$dist/404.html" ] && [ ! -L "$dist/404.html" ] || die "the dist directory has no non-empty 404.html at its top"
link="$(find "$dist" -type l -print -quit)"
[ -z "$link" ] || die "the dist directory holds a symlink: $link"
odd="$(find "$dist" ! -type f ! -type d ! -type l -print -quit)"
[ -z "$odd" ] || die "the dist directory holds an entry that is neither a regular file nor a directory: $odd"

tmp="$(mktemp -d "${TMPDIR:-/tmp}/restact-docs-tarball.XXXXXX")" || die "cannot create a temporary directory"
trap 'rm -rf "$tmp"' EXIT
name="restactd-docs-$version"
python3 -I - "$name" "$dist" "$tmp" "$mtime" <<'PY' || die "packing failed"
import gzip, os, sys, tarfile
name, dist, tmp, mtime = sys.argv[1:5]
mtime = int(mtime)
entries = [(name, None)]
def onerr(e):
    raise e
for root, dirs, files in os.walk(dist, onerror=onerr):
    rel = os.path.relpath(root, dist)
    for d in dirs:
        entries.append((name + "/" + (d if rel == "." else rel + "/" + d), None))
    for f in files:
        entries.append((name + "/" + (f if rel == "." else rel + "/" + f), os.path.join(root, f)))
entries.sort(key=lambda e: e[0].encode())
with open(os.path.join(tmp, name + ".tar.gz"), "wb") as raw:
    with gzip.GzipFile(filename="", mode="wb", fileobj=raw, compresslevel=9, mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w", format=tarfile.GNU_FORMAT) as tf:
            for arc, src in entries:
                ti = tarfile.TarInfo(arc)
                ti.uid = ti.gid = 0
                ti.uname = ti.gname = "root"
                ti.mtime = mtime
                if src is None:
                    ti.type = tarfile.DIRTYPE
                    ti.mode = 0o755
                    tf.addfile(ti)
                else:
                    ti.mode = 0o644
                    ti.size = os.path.getsize(src)
                    with open(src, "rb") as fh:
                        tf.addfile(ti, fh)
PY
(cd "$tmp" && sha256sum -- "$name.tar.gz" > "$name.tar.gz.sha256") || die "sha256sum failed"
mkdir -p "$out" || die "cannot create $out"
mv "$tmp/$name.tar.gz" "$tmp/$name.tar.gz.sha256" "$out/" || die "cannot write into $out"
