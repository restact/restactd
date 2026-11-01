#!/usr/bin/env bash
# The glibc floor of a Linux release (release.md 16.1): no ELF may need a GLIBC_ symbol version newer
# than the floor (default 2.28, what manylinux_2_28 builds against).
#   check-glibc-floor.sh [--max X.Y] [--target T] ELF...
# A *-apple-darwin target exits 0 at once (the check is Linux-ELF only). Otherwise a missing file, a
# non-ELF file, no files, or any needed GLIBC_ version above --max exits 1 and names file and version.
set -euo pipefail
max=2.28; target=""
while [ $# -gt 0 ]; do
  case "$1" in
    --max) [ $# -ge 2 ] || { echo "usage: check-glibc-floor.sh [--max X.Y] [--target T] ELF..." >&2; exit 2; }; max="$2"; shift 2 ;;
    --target) [ $# -ge 2 ] || { echo "usage: check-glibc-floor.sh [--max X.Y] [--target T] ELF..." >&2; exit 2; }; target="$2"; shift 2 ;;
    --) shift; break ;;
    *) break ;;
  esac
done
case "$target" in *-apple-darwin) echo "check-glibc-floor: $target is not ELF; skipped"; exit 0 ;; esac
[ $# -gt 0 ] || { echo "check-glibc-floor: no ELF files given" >&2; exit 1; }
command -v readelf >/dev/null 2>&1 || { echo "check-glibc-floor: readelf (binutils) is required" >&2; exit 1; }
rc=0
for f in "$@"; do
  if [ ! -f "$f" ]; then echo "check-glibc-floor: $f: no such file" >&2; rc=1; continue; fi
  if [ "$(head -c 4 "$f" | od -An -c | tr -d ' ')" != '177ELF' ]; then echo "check-glibc-floor: $f: not an ELF file" >&2; rc=1; continue; fi
  worst="$(readelf -V "$f" 2>/dev/null | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' | sort -u -t. -k1,1n -k2,2n -k3,3n | tail -1 || true)"
  if [ -z "$worst" ]; then echo "ok   $f: needs no versioned GLIBC symbol"; continue; fi
  top="$(printf '%s\n%s\n' "$max" "$worst" | sort -t. -k1,1n -k2,2n -k3,3n | tail -1)"
  if [ "$top" != "$max" ] && [ "$worst" != "$max" ]; then
    echo "FAIL $f: needs GLIBC_$worst, above the floor GLIBC_$max" >&2; rc=1
  else
    echo "ok   $f: needs at most GLIBC_$worst (floor $max)"
  fi
done
exit "$rc"
