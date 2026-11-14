#!/usr/bin/env bash
# Keeps examples/js-runner/quickjs/rquickjs-sys/ equal to "the pristine rquickjs-sys crate named by SOURCE, minus
# EXCLUDE, plus patches/*.patch" (ADR-0173), so the series is the whole diff against upstream a reviewer reads.
#
#   --check     (default) exit 0 good; 1 the tree or the manifest is wrong (stderr names the offender); 2 the
#               pristine crate is unavailable, does not match SHA256, or SOURCE is malformed (fail closed). Writes nothing.
#   --write     as --check, then makes the tree match; on exit 2 the tree is left untouched.
#   --selftest  runs scripts/quickjs-vendor-selftest.sh.
#
# Env (the selftest's fixtures; the defaults are the repo's real paths, relative to the repo root):
#   QUICKJS_VENDOR_DIR       dir holding SOURCE, patches/ and rquickjs-sys/
#   QUICKJS_VENDOR_MANIFEST  dir holding the runner's Cargo.toml and Cargo.lock
#   QUICKJS_VENDOR_CRATE     a local pristine .crate; the only source when set, still verified against SHA256
set -u
export LC_ALL=C
mode="${1:---check}"
case "$mode" in
  --check|--write) ;;
  --selftest) exec bash "$(dirname "$0")/quickjs-vendor-selftest.sh" ;;
  *) echo "usage: quickjs-vendor.sh [--check|--write|--selftest]" >&2; exit 2 ;;
esac

if [ -z "${QUICKJS_VENDOR_DIR:-}" ] && [ -z "${QUICKJS_VENDOR_MANIFEST:-}" ]; then
  cd "$(dirname "$0")/.." || exit 2
fi
VDIR="${QUICKJS_VENDOR_DIR:-examples/js-runner/quickjs}"
MDIR="${QUICKJS_VENDOR_MANIFEST:-examples/js-runner}"
TREE="$VDIR/rquickjs-sys"

die2() { echo "quickjs-vendor: $*" >&2; exit 2; }
rc=0
bad() { echo "quickjs-vendor: $*" >&2; rc=1; }
sha256() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }

[ -f "$VDIR/SOURCE" ] || die2 "$VDIR/SOURCE is missing"
src() { sed -n "s/^$1=//p" "$VDIR/SOURCE" | head -n1; }
CRATE="$(src CRATE)"; VERSION="$(src VERSION)"; SHA="$(src SHA256)"; URL="$(src URL)"; EXCLUDE="$(src EXCLUDE)"
[ -n "$CRATE" ] && [ -n "$VERSION" ] || die2 "SOURCE needs CRATE and VERSION"
printf %s "$SHA" | grep -Eq '^[0-9a-f]{64}$' || die2 "SOURCE has no valid SHA256 (64 hex digits)"

W="$(mktemp -d "${TMPDIR:-/tmp}/quickjs-vendor.XXXXXX")" || die2 "cannot make a temp dir"
trap 'rm -rf "$W"' EXIT

# The pristine crate: a given file, else the cargo cache, else a download. Every source is verified.
crate="${QUICKJS_VENDOR_CRATE:-}"
if [ -n "$crate" ]; then
  [ -f "$crate" ] || die2 "pristine crate $crate is not a file"
else
  for f in "${CARGO_HOME:-$HOME/.cargo}"/registry/cache/*/"$CRATE-$VERSION.crate"; do
    [ -f "$f" ] && [ "$(sha256 "$f")" = "$SHA" ] && { crate="$f"; break; }
  done
  if [ -z "$crate" ]; then
    [ -n "$URL" ] || die2 "no pristine crate in the cargo cache and SOURCE has no URL"
    curl -fsSL -o "$W/dl.crate" "$URL" || die2 "cannot download the pristine crate from $URL"
    crate="$W/dl.crate"
  fi
fi
[ "$(sha256 "$crate")" = "$SHA" ] || die2 "pristine crate $crate does not match the SHA256 pinned in SOURCE (checksum mismatch)"

mkdir "$W/x" && tar -xzf "$crate" -C "$W/x" || die2 "cannot unpack the pristine crate"
EXP="$W/x/$CRATE-$VERSION"
[ -d "$EXP" ] || die2 "the pristine crate has no $CRATE-$VERSION/ directory"
for e in $EXCLUDE; do rm -rf "${EXP:?}/$e"; done

nseries=0
for p in "$VDIR"/patches/*.patch; do
  [ -f "$p" ] || continue
  nseries=$((nseries + 1))
  ( cd "$EXP" && git apply --directory=quickjs "$OLDPWD/$p" ) 2>"$W/apply.err" || { bad "patch $(basename "$p") does not apply: $(head -n3 "$W/apply.err" | tr '\n' ' ')"; }
done
# An empty series means the vendored copy has no reason to exist; ALLOW_EMPTY_SERIES is the opt-in for the
# stage where the mechanism lands before its first patch.
[ "$nseries" -gt 0 ] || [ "$(src ALLOW_EMPTY_SERIES)" = 1 ] || bad "the patch series is empty: delete the vendored tree, SOURCE and the [patch]/exclude wiring"

# Compare the expected tree with what git sees under TREE: tracked, untracked and ignored files all count.
if [ "$mode" = --check ]; then
  ( cd "$EXP" && find . -type f | sed 's|^\./||' | sort ) > "$W/want"
  git ls-files -c -o -z -- "$TREE" | tr '\0' '\n' | sed "s|^$TREE/||" | sort -u > "$W/have"
  { comm -13 "$W/want" "$W/have" | sed 's|^|unexpected file in the vendored tree: |'
    comm -23 "$W/want" "$W/have" | sed 's|^|file missing from the vendored tree: |'
    comm -12 "$W/want" "$W/have" | while IFS= read -r f; do
      cmp -s "$EXP/$f" "$TREE/$f" || echo "vendored file differs from pristine + series: $f"
    done; } > "$W/diffs"
  if [ -s "$W/diffs" ]; then sed 's|^|quickjs-vendor: |' "$W/diffs" >&2; rc=1; fi
else
  rm -rf "$TREE" && mkdir -p "$(dirname "$TREE")" && cp -R "$EXP" "$TREE" || die2 "cannot write $TREE"
fi

# The wiring: a silent fall-back to the unpatched registry crate is the failure these catch.
toml="$MDIR/Cargo.toml"; lock="$MDIR/Cargo.lock"
[ -f "$toml" ] && [ -f "$lock" ] || die2 "$MDIR has no Cargo.toml or Cargo.lock"
awk '/^\[patch\.crates-io\]/{s=1;next} /^\[/{s=0} s && /^rquickjs-sys[ ]*=.*path = "quickjs\/rquickjs-sys"/{f=1} END{exit !f}' "$toml" \
  || bad "$toml has no [patch.crates-io] rquickjs-sys = { path = \"quickjs/rquickjs-sys\" }"
grep -Eq '^exclude = \[.*"quickjs/rquickjs-sys"' "$toml" || bad "$toml: [workspace] exclude must list quickjs/rquickjs-sys (third-party code is not a member)"
grep -Eq '^rquickjs = .*version = "=' "$toml" || bad "$toml: rquickjs must be pinned with ="
blk="$(awk '/^name = "rquickjs-sys"$/{s=1;next} s&&/^(\[\[|$)/{exit} s{print}' "$lock")"
[ -n "$blk" ] || bad "$lock has no rquickjs-sys entry"
printf '%s\n' "$blk" | grep -q '^version = "'"$VERSION"'"$' || bad "$lock: rquickjs-sys is not version $VERSION (a bump left the [patch] unused)"
printf '%s\n' "$blk" | grep -Eq '^(source|checksum) = ' && bad "$lock: rquickjs-sys comes from the registry (source/checksum), not the vendored path"

exit "$rc"
