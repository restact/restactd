#!/usr/bin/env bash
# Guard: the Playwright image the docs build runs in (PLAYWRIGHT_IMAGE in the Makefile) carries the same
# Playwright version as docs-site/pnpm-lock.yaml, and is pinned by digest. A browser build that differs from
# the library's pin makes Playwright refuse to launch it.
# Usage: check-playwright-image.sh [ROOT]. Exit 1 with a line saying what to change.
set -u
root="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
mk="$root/Makefile"
lock="$root/docs-site/pnpm-lock.yaml"
fail() { echo "check-playwright-image: $*" >&2; exit 1; }
[ -f "$mk" ] && [ -f "$lock" ] || fail "missing $mk or $lock"

ref="$(sed -nE 's/^PLAYWRIGHT_IMAGE[[:space:]]*[?:]?=[[:space:]]*([^[:space:]]+)[[:space:]]*$/\1/p' "$mk")"
[ "$(printf '%s\n' "$ref" | grep -c .)" = 1 ] || fail "Makefile must assign PLAYWRIGHT_IMAGE exactly once"
printf '%s' "$ref" | grep -Eq '^mcr\.microsoft\.com/playwright:v[0-9]+\.[0-9]+\.[0-9]+-[a-z]+@sha256:[0-9a-f]{64}$' \
  || fail "PLAYWRIGHT_IMAGE must be mcr.microsoft.com/playwright:vX.Y.Z-<distro>@sha256:<64 hex> (tag and digest), got: $ref"
tag="$(printf '%s' "$ref" | sed -E 's/^[^:]+:v([0-9.]+)-.*/\1/')"

vers="$(sed -nE 's/^  playwright@([0-9][^:(]*):.*/\1/p' "$lock" | sort -u)"
[ -n "$vers" ] || fail "no playwright entry in docs-site/pnpm-lock.yaml"
[ "$(printf '%s\n' "$vers" | grep -c .)" = 1 ] || fail "docs-site/pnpm-lock.yaml resolves several playwright versions: $(echo $vers)"
[ "$vers" = "$tag" ] || fail "PLAYWRIGHT_IMAGE is v$tag but docs-site/pnpm-lock.yaml locks playwright $vers; the tracker is the source of truth: edit the FROM line in scripts/ci/image-pins/Dockerfile (tag, and digest from \`docker buildx imagetools inspect <image>\`) to the locked version, then run make sync-image-pins to copy it into the Makefile; a playwright bump changes both in one PR"
echo "check-playwright-image: ok (playwright $vers)"
