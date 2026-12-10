#!/usr/bin/env bash
# Keeps examples/js-runner/quickjs/rquickjs-sys/ equal to "the pristine rquickjs-sys crate named by SOURCE, minus
# EXCLUDE, plus patches/*.patch (C, under quickjs/) and crate-patches/*.patch (build.rs only)" (ADR-0182),
# so the series is the whole diff against upstream a reviewer reads.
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
CRATE="$(src CRATE)"; VERSION="$(src VERSION)"; SHA="$(src SHA256)"; EXCLUDE="$(src EXCLUDE)"
[ -n "$CRATE" ] && [ -n "$VERSION" ] || die2 "SOURCE needs CRATE and VERSION"
# The download URL is derived, never read from SOURCE: SHA256 is the only anchor now that the lock carries no
# checksum, so a PR must not be able to point the check at a crate it repacked.
URL="https://static.crates.io/crates/$CRATE/$CRATE-$VERSION.crate"
printf %s "$SHA" | grep -Eq '^[0-9a-f]{64}$' || die2 "SOURCE has no valid SHA256 (64 hex digits)"

W="$(mktemp -d "${TMPDIR:-/tmp}/quickjs-vendor.XXXXXX")" || die2 "cannot make a temp dir"
# Absolute and physical, so it can serve as the git ceiling below whatever form TMPDIR takes.
W="$(cd "$W" && pwd -P)" || die2 "cannot resolve the temp dir"
trap 'rm -rf "$W"' EXIT
# git reads GIT_CEILING_DIRECTORIES as a colon-separated list, so a work directory with a colon in its path would
# leave git apply free to skip every patch with exit 0, and --write would then write the pristine tree.
case "$W" in *:*) die2 "the work directory $W contains a colon: point TMPDIR at a path without one" ;; esac

# The pristine crate: a given file, else the cargo cache, else a download. Every source is verified.
crate="${QUICKJS_VENDOR_CRATE:-}"
if [ -n "$crate" ]; then
  [ -f "$crate" ] || die2 "pristine crate $crate is not a file"
else
  for f in "${CARGO_HOME:-$HOME/.cargo}"/registry/cache/*/"$CRATE-$VERSION.crate"; do
    [ -f "$f" ] && [ "$(sha256 "$f")" = "$SHA" ] && { crate="$f"; break; }
  done
  if [ -z "$crate" ]; then
    curl -fsSL --max-time 120 -o "$W/dl.crate" "$URL" || die2 "cannot download the pristine crate from $URL"
    crate="$W/dl.crate"
  fi
fi
[ "$(sha256 "$crate")" = "$SHA" ] || die2 "pristine crate $crate does not match the SHA256 pinned in SOURCE (checksum mismatch)"

mkdir "$W/x" && tar -xzf "$crate" -C "$W/x" || die2 "cannot unpack the pristine crate"
EXP="$W/x/$CRATE-$VERSION"
[ -d "$EXP" ] || die2 "the pristine crate has no $CRATE-$VERSION/ directory"
# EXCLUDE entries are literal crate-relative paths: no glob expansion, and a stale entry is an error.
set -f
for e in $EXCLUDE; do
  [ -e "$EXP/$e" ] || bad "EXCLUDE entry '$e' matches nothing in the pristine crate"
  rm -rf "${EXP:?}/$e"
done
set +f

# A patch may only touch files the crate compiles; the public header and the rquickjs Rust code stay pristine.
# The allowlist is checked on the applied result, not on the patch headers, so no patch format (rename, copy,
# binary, quoted names) can reach another file; adding or removing any file is refused outright.
# dtoa.c and dtoa.h are a maintainer exception (Chris, 2026-12-09): js_atod read a long run of digits, 56M fuel for 1M of them, in
# one block with no poll, and its poll hook lives in those two files (restactd#2046).
ALLOWED="quickjs/quickjs.c quickjs/libunicode.c quickjs/libunicode.h quickjs/libregexp.c quickjs/libregexp.h quickjs/cutils.h quickjs/dtoa.c quickjs/dtoa.h"
cp -R "$EXP" "$W/pristine" || die2 "cannot copy the pristine crate"
nseries=0
for p in "$VDIR"/patches/*.patch; do
  [ -f "$p" ] || continue
  nseries=$((nseries + 1))
  # Binary hunks hide their content from review, and a mode line can turn an allowed path into a symlink.
  grep -Eq '^(GIT binary patch|Binary files |(old|new|new file|deleted file) mode )' "$p" \
    && bad "patch $(basename "$p") has a binary hunk or a mode change: only text edits to existing files are allowed"
  # The ceiling stops git apply from finding a repository that encloses TMPDIR, which would resolve the patch
  # paths against that repository and skip the patch. It cannot hold a colon, which is refused above.
  ( cd "$EXP" && GIT_CEILING_DIRECTORIES="$W" git apply --directory=quickjs "$OLDPWD/$p" ) 2>"$W/apply.err" || { bad "patch $(basename "$p") does not apply: $(head -n3 "$W/apply.err" | tr '\n' ' ')"; }
done
( cd "$W/pristine" && find . ! -type d | sed 's|^\./||' | sort ) > "$W/p0"
( cd "$EXP" && find . ! -type d | sed 's|^\./||' | sort ) > "$W/p1"
{ comm -23 "$W/p0" "$W/p1"; comm -13 "$W/p0" "$W/p1"; } > "$W/addrm"
if [ -s "$W/addrm" ]; then
  sed 's|^|quickjs-vendor: the patch series adds or removes a file (only edits to existing files are allowed): |' "$W/addrm" >&2; rc=1
fi
# Names come from the hash-pinned crate here, so the word match below cannot be gamed.
comm -12 "$W/p0" "$W/p1" | while IFS= read -r f; do cmp -s "$W/pristine/$f" "$EXP/$f" || echo "$f"; done | while IFS= read -r f; do
  case " $ALLOWED " in *" $f "*) ;; *) echo "quickjs-vendor: the patch series changes $f, which is not in the allowlist ($ALLOWED)" >&2; echo "$f" >> "$W/offlimits" ;; esac
done
[ ! -s "$W/offlimits" ] || rc=1

# The crate-level series (crate-patches/, applied at the crate root) may edit build.rs only, judged on its own change
# set so neither series borrows the other's allowlist (ADR-0182).
CRATE_ALLOWED="build.rs"
cp -R "$EXP" "$W/afterc" || die2 "cannot copy the patched crate"
for p in "$VDIR"/crate-patches/*.patch; do
  [ -f "$p" ] || continue
  n="$(basename "$p")"
  grep -Eq '^(GIT binary patch|Binary files |(old|new|new file|deleted file) mode )' "$p" \
    && bad "crate patch $n has a binary hunk or a mode change: only text edits to existing files are allowed"
  ( cd "$EXP" && GIT_CEILING_DIRECTORIES="$W" git apply "$OLDPWD/$p" ) 2>"$W/apply.err" || { bad "crate patch $n does not apply: $(head -n3 "$W/apply.err" | tr '\n' ' ')"; }
done
( cd "$W/afterc" && find . ! -type d | sed 's|^\./||' | sort ) > "$W/c0"
( cd "$EXP" && find . ! -type d | sed 's|^\./||' | sort ) > "$W/c1"
{ comm -23 "$W/c0" "$W/c1"; comm -13 "$W/c0" "$W/c1"; } > "$W/caddrm"
if [ -s "$W/caddrm" ]; then
  sed 's|^|quickjs-vendor: the crate patch series adds or removes a file (only edits to existing files are allowed): |' "$W/caddrm" >&2; rc=1
fi
comm -12 "$W/c0" "$W/c1" | while IFS= read -r f; do cmp -s "$W/afterc/$f" "$EXP/$f" || echo "$f"; done | while IFS= read -r f; do
  case " $CRATE_ALLOWED " in *" $f "*) ;; *) echo "quickjs-vendor: the crate patch series changes $f, which is not in the crate allowlist ($CRATE_ALLOWED)" >&2; echo "$f" >> "$W/coffl" ;; esac
done
[ ! -s "$W/coffl" ] || rc=1
# ALLOW_EMPTY_SERIES is allowed only while the series is empty, so it is deleted with the first patch.
allow_empty="$(src ALLOW_EMPTY_SERIES)"
if [ "$nseries" -eq 0 ] && [ "$allow_empty" != 1 ]; then
  bad "the patch series is empty: delete the vendored tree, SOURCE and the [patch]/exclude wiring"
elif [ "$nseries" -gt 0 ] && [ -n "$allow_empty" ]; then
  bad "SOURCE sets ALLOW_EMPTY_SERIES but the series has $nseries patch(es): delete the line"
fi

# Compare the expected tree with what git sees under TREE: tracked, untracked and ignored files all count.
if [ "$mode" = --check ]; then
  ( cd "$EXP" && find . -type f | sed 's|^\./||' | sort ) > "$W/want"
  # cmp follows a symlink, so a committed link would pass the content comparison.
  git ls-files -s -- "$TREE" | grep -q '^120000' && bad "the vendored tree has a symlink; only regular files are allowed"
  git ls-files -c -o -z -- "$TREE" | tr '\0' '\n' | sed "s|^$TREE/||" | sort -u > "$W/have"
  { comm -13 "$W/want" "$W/have" | sed 's|^|unexpected file in the vendored tree: |'
    comm -23 "$W/want" "$W/have" | sed 's|^|file missing from the vendored tree: |'
    comm -12 "$W/want" "$W/have" | while IFS= read -r f; do
      cmp -s "$EXP/$f" "$TREE/$f" || echo "vendored file differs from pristine + series: $f"
    done; } > "$W/diffs"
  if [ -s "$W/diffs" ]; then sed 's|^|quickjs-vendor: |' "$W/diffs" >&2; rc=1; fi
elif [ "$rc" -eq 0 ]; then
  rm -rf "$TREE" && mkdir -p "$(dirname "$TREE")" && cp -R "$EXP" "$TREE" || die2 "cannot write $TREE"
fi

# The wiring: a silent fall-back to the unpatched registry crate is the failure these catch.
toml="$MDIR/Cargo.toml"; lock="$MDIR/Cargo.lock"
[ -f "$toml" ] && [ -f "$lock" ] || die2 "$MDIR has no Cargo.toml or Cargo.lock"
awk '/^\[patch\.crates-io\]/{s=1;next} /^\[/{s=0} s && /^rquickjs-sys[ ]*=.*path = "quickjs\/rquickjs-sys"/{f=1} END{exit !f}' "$toml" \
  || bad "$toml has no [patch.crates-io] rquickjs-sys = { path = \"quickjs/rquickjs-sys\" }"
grep -Eq '^exclude = \[.*"quickjs/rquickjs-sys"' "$toml" || bad "$toml: [workspace] exclude must list quickjs/rquickjs-sys (third-party code is not a member)"
grep -Eq '^rquickjs = .*version = "=' "$toml" || bad "$toml: rquickjs must be pinned with ="
[ "$(grep -c '^name = "rquickjs-sys"$' "$lock")" -eq 1 ] || bad "$lock must have exactly one rquickjs-sys entry"
blk="$(awk '/^name = "rquickjs-sys"$/{s=1;next} s&&/^(\[\[|$)/{exit} s{print}' "$lock")"
[ -n "$blk" ] || bad "$lock has no rquickjs-sys entry"
# A cargo config patch overrides the manifest's and still yields a source-less lock entry, so look for one on the
# way up to the repo root and in CARGO_HOME.
d="$(cd "$MDIR" && pwd -P)"; top="$(git rev-parse --show-toplevel 2>/dev/null)"; top="$(cd "$top" 2>/dev/null && pwd -P)"
while :; do
  for c in "$d"/.cargo/config "$d"/.cargo/config.toml; do
    [ -f "$c" ] && grep -qiE 'rquickjs|\\[uU]' "$c" && bad "cargo config $c mentions rquickjs or has a \\u escape (a [patch] there would override the manifest)"
  done
  [ "$d" = "$top" ] || [ "$d" = / ] && break
  d="$(dirname "$d")"
done
for c in "${CARGO_HOME:-${HOME:-/nonexistent}/.cargo}"/config "${CARGO_HOME:-${HOME:-/nonexistent}/.cargo}"/config.toml; do
  [ -f "$c" ] && grep -qiE 'rquickjs|\\[uU]' "$c" && bad "cargo config $c mentions rquickjs or has a \\u escape (a [patch] there would override the manifest)"
done
printf '%s\n' "$blk" | grep -q '^version = "'"$VERSION"'"$' || bad "$lock: rquickjs-sys is not version $VERSION (a bump left the [patch] unused)"
printf '%s\n' "$blk" | grep -Eq '^(source|checksum) = ' && bad "$lock: rquickjs-sys comes from the registry (source/checksum), not the vendored path"

exit "$rc"
