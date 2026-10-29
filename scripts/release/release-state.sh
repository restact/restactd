#!/usr/bin/env bash
# What state is the GitHub Release for a tag in (restact#485 T11, r2 finding 2)?
#
#   release-state.sh [--require-draft] TAG        gh needs GH_REPO and GH_TOKEN in the environment
#
# Asks `gh release view TAG --json isDraft`. A re-run must never touch a published release.
#   release not found     prints `absent`, exit 0       (--require-draft: exit 1)
#   found, a draft        prints `draft`, exit 0
#   found, published      exit 1, `release-state: TAG is already published`
#   any other error       exit 1 with gh's own message: an API failure is never read as "absent"
# A missing or invisible repository also reads as `absent` ("release not found"), which is harmless:
# `gh release create` then fails closed against that repository.
# Usage: exit 2.
set -u
export LC_ALL=C

die() { printf 'release-state: %s\n' "$*" >&2; exit 1; }
usage() { printf 'usage: release-state.sh [--require-draft] TAG\n' >&2; exit 2; }

REQUIRE=0
if [ "${1:-}" = --require-draft ]; then REQUIRE=1; shift; fi
[ $# -eq 1 ] || usage
TAG="$1"
[[ "$TAG" =~ ^v[0-9A-Za-z.+-]+$ ]] || usage

errf="$(mktemp "${TMPDIR:-/tmp}/release-state.XXXXXX")" || die "cannot create a temporary file"
trap 'rm -f "$errf"' EXIT

if out="$(gh release view "$TAG" --json isDraft 2>"$errf")"; then
  draft="$(printf '%s' "$out" | jq -r '.isDraft' 2>/dev/null)" || draft=""
  case "$draft" in
    true) printf 'draft\n' ;;
    false) die "$TAG is already published" ;;
    *) die "gh release view $TAG gave no isDraft: $out" ;;
  esac
else
  if grep -q 'release not found' "$errf"; then
    [ "$REQUIRE" -eq 0 ] || die "$TAG has no release, expected a draft"
    printf 'absent\n'
  else
    die "gh release view $TAG failed: $(cat "$errf")"
  fi
fi
