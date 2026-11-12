#!/usr/bin/env bash
# Packaging gate for the four publishable crates (restact-cwasm, restactd, restact-conformance, restact).
#   package-check.sh --listing-dir DIR   check DIR/<crate>.list (the .crate's file list) and
#                                        DIR/<crate>.bytes (the .crate size in bytes)
#   package-check.sh                     build the real .crate files on a scratch copy (release.md 6.4), then check them:
#                                        git archive of the checkout -> strip `publish = false` ->
#                                        cargo package --workspace --no-verify --offline --locked
#   package-check.sh --verify            the same, but cargo also builds each .crate from its unpacked contents and
#                                        resolves against the live crates.io index (no --no-verify, no --offline): the
#                                        weekly workflow's check that a publish would succeed (restact#529). Needs the
#                                        network and a full build of every crate.
# Run from a git checkout (`make package-check`). Uncommitted tracked changes are included (git stash create).
# Rules: each package lists Cargo.toml and README.md; restactd also carries wit/world.wit and the sqlx
# migrations; no tests/ path (restact alone keeps tests/fixtures/, which its src includes), no CLAUDE.md,
# no other fixtures dir; no .crate over 5 MiB (crates.io's limit is 10 MB; this keeps headroom).
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CRATES="restact-cwasm restactd restact-conformance restact"
CAP=5242880
dir=""
pkgflags=(--no-verify --offline)
case "${1:-}" in
  --listing-dir) dir="${2:?--listing-dir needs a directory}" ;;
  --verify) pkgflags=() ;;
  "") ;;
  *) echo "usage: package-check.sh [--listing-dir DIR | --verify]" >&2; exit 2 ;;
esac
if [ -z "$dir" ]; then
  work="$(mktemp -d "${TMPDIR:-/tmp}/package-check.XXXXXX")"; trap 'rm -rf "$work"' EXIT
  dir="$work/listings"; mkdir -p "$dir" "$work/src"
  cd "$ROOT" || exit 2
  git rev-parse --git-dir >/dev/null 2>&1 || { echo "package-check: not a git checkout ($ROOT)" >&2; exit 2; }
  tree="$(git stash create 2>/dev/null)"; [ -n "$tree" ] || tree=HEAD
  git archive "$tree" | tar -x -C "$work/src" || { echo "package-check: git archive failed" >&2; exit 1; }
  # The manifests say publish = false until the flip-day change; the scratch copy drops it so cargo packages them.
  rm -f "$work/src/mise.toml"   # an untrusted mise config would stop the cargo shim
  find "$work/src" -name Cargo.toml -not -path '*/examples/*' -not -path '*/sdk/*' -exec sed -i '/^publish = false[[:space:]]*$/d' {} +
  ( cd "$work/src" && CARGO_TARGET_DIR="$work/target" cargo package --workspace ${pkgflags[@]+"${pkgflags[@]}"} --locked --allow-dirty >&2 ) \
    || { echo "package-check: cargo package --workspace failed" >&2; exit 1; }
  for c in $CRATES; do
    f="$(ls "$work/target/package/$c"-[0-9]*.crate 2>/dev/null | head -1)"
    [ -n "$f" ] || { echo "package-check: $c: cargo produced no .crate" >&2; exit 1; }
    # file list relative to the crate root (drop the <name>-<version>/ prefix and the generated manifest files)
    tar -tzf "$f" | sed -E 's|^[^/]+/||' | grep -v '/$' | grep -v '^$' > "$dir/$c.list"
    wc -c < "$f" | tr -d ' ' > "$dir/$c.bytes"
  done
fi
fail=0
err() { echo "package-check: $1: $2" >&2; fail=1; }
for c in $CRATES; do
  l="$dir/$c.list"; b="$dir/$c.bytes"
  if [ ! -f "$l" ]; then err "$c" "no package listing ($l)"; continue; fi
  for f in Cargo.toml README.md; do grep -qxF "$f" "$l" || err "$c" "package does not list $f"; done
  if grep -qE '(^|/)CLAUDE\.md$' "$l"; then err "$c" "package lists a CLAUDE.md"; fi
  if [ "$c" = restact ]; then
    if grep -E '(^|/)(tests|fixtures)/' "$l" | grep -vqE '^tests/fixtures/'; then err "$c" "package lists a tests/ or fixtures path other than tests/fixtures/"; fi
  # src/tests/*.rs are the lib's unit-test sources; any other tests/ or fixtures path is refused.
  elif grep -vE '^src/tests/[^/]+\.rs$' "$l" | grep -qE '(^|/)(tests|fixtures)/'; then err "$c" "package lists a tests/ or fixtures path"; fi
  if [ "$c" = restactd ]; then
    grep -qxF wit/world.wit "$l" || err "$c" "package does not list wit/world.wit (bindgen! reads it)"
    grep -qxF src/pg/migrations/0001_init.sql "$l" || err "$c" "package does not list the sqlx migrations (src/pg/migrations/)"
  fi
  if [ ! -f "$b" ]; then err "$c" "no size file ($b)"
  else
    n="$(tr -d '[:space:]' < "$b")"
    case "$n" in ''|*[!0-9]*) err "$c" "size file is not a number: $n" ;; *) [ "$n" -le "$CAP" ] || err "$c" ".crate is $n bytes, over the 5 MiB cap ($CAP)" ;; esac
  fi
done
[ "$fail" -eq 0 ] && echo "package-check: ok" || exit 1
