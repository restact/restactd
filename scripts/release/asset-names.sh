#!/usr/bin/env bash
# The names publish uploads: exactly those checksums.txt lists (restact#485 T11, r2 finding 6).
#
#   asset-names.sh ASSETS_DIR
#
# Succeeds only when `sha256sum -c checksums.txt` passes AND ASSETS_DIR holds exactly the listed files
# plus checksums.txt: `sha256sum -c` alone ignores a file it does not list. Then prints the listed
# names, one per line (never checksums.txt itself). Failure: exit 1, `asset-names: <reason>` on stderr
# naming the offender, nothing on stdout. Usage: exit 2.
set -u
export LC_ALL=C

die() { printf 'asset-names: %s\n' "$*" >&2; exit 1; }
[ $# -eq 1 ] || { printf 'usage: asset-names.sh ASSETS_DIR\n' >&2; exit 2; }
DIR="$1"
[ -d "$DIR" ] || die "the assets directory $DIR does not exist"
[ -f "$DIR/checksums.txt" ] && [ ! -L "$DIR/checksums.txt" ] || die "$DIR/checksums.txt is missing or not a regular file"

LISTED="$(sed -E 's/^[0-9a-f]{64} [ *]//' "$DIR/checksums.txt" | sort)" || die "cannot read checksums.txt"
[ -n "$LISTED" ] || die "checksums.txt lists nothing"
while IFS= read -r n; do
  case "$n" in */* | "" | . | .. | checksums.txt) die "checksums.txt lists a name that is not a plain file name: $n" ;; esac
done <<<"$LISTED"

HAVE="$(cd "$DIR" && find . -mindepth 1 -maxdepth 1 ! -name checksums.txt -printf '%f\n' | sort)" || die "cannot list $DIR"
extra="$(comm -13 <(printf '%s\n' "$LISTED") <(printf '%s\n' "$HAVE") | sed '/^$/d')"
missing="$(comm -23 <(printf '%s\n' "$LISTED") <(printf '%s\n' "$HAVE") | sed '/^$/d')"
[ -z "$extra" ] || die "file(s) in $DIR that checksums.txt does not list: $(printf '%s' "$extra" | tr '\n' ' ')"
[ -z "$missing" ] || die "listed file(s) missing from $DIR: $(printf '%s' "$missing" | tr '\n' ' ')"
while IFS= read -r n; do
  [ -f "$DIR/$n" ] && [ ! -L "$DIR/$n" ] || die "$n is not a regular file"
done <<<"$LISTED"

(cd "$DIR" && sha256sum -c checksums.txt) >&2 || die "sha256sum -c checksums.txt failed"
printf '%s\n' "$LISTED"
