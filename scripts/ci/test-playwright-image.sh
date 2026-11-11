#!/usr/bin/env bash
# Self-test for check-playwright-image.sh: a good fixture passes; a version mismatch, a missing digest, a
# floating tag, a missing assignment and a lock with no playwright entry each fail. Then the guard runs on the tree.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
guard="$here/check-playwright-image.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-playwright-image.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
DG="sha256:$(printf 'a%.0s' $(seq 64))"
n=0
# row <want pass|fail> <label> <Makefile line> <lock playwright version, empty for none>
row() {
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/docs-site"
  printf '%s\n' "$3" > "$D/Makefile"
  printf 'packages:\n\n  other@1.0.0:\n    x: y\n' > "$D/docs-site/pnpm-lock.yaml"
  [ -z "$4" ] || printf '\n  playwright@%s:\n    resolution: {integrity: x}\n' "$4" >> "$D/docs-site/pnpm-lock.yaml"
  OUT="$("$guard" "$D" 2>&1)"; RC=$?
  if { [ "$1" = pass ] && [ "$RC" -eq 0 ]; } || { [ "$1" = fail ] && [ "$RC" -ne 0 ]; }; then echo "ok   - $2"
  else echo "FAIL - $2 (rc=$RC: $OUT)"; fail=1; fi
}
IMG="mcr.microsoft.com/playwright:v1.64.1-noble"
row pass "tag equals the lock, digest present"  "PLAYWRIGHT_IMAGE := $IMG@$DG" 1.64.1
row fail "tag differs from the lock"            "PLAYWRIGHT_IMAGE := $IMG@$DG" 1.65.0
row fail "no digest"                            "PLAYWRIGHT_IMAGE := $IMG" 1.64.1
row fail "short digest"                         "PLAYWRIGHT_IMAGE := $IMG@sha256:abc" 1.64.1
row fail "floating tag"                         "PLAYWRIGHT_IMAGE := mcr.microsoft.com/playwright:latest@$DG" 1.64.1
row fail "no assignment"                        "OTHER := x" 1.64.1
row fail "lock has no playwright"               "PLAYWRIGHT_IMAGE := $IMG@$DG" ""
"$guard"; [ $? -eq 0 ] && echo "ok   - the tree" || { echo "FAIL - the tree"; fail=1; }
exit "$fail"
