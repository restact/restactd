#!/usr/bin/env bash
# Self-test for check-playwright-image.sh: a good fixture passes; a version mismatch, a missing digest, a
# floating tag, a missing assignment and a lock with no playwright entry each fail. Then the guard runs on the tree.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
guard="$here/check-playwright-image.sh"
root="$(cd "$here/../.." && pwd)"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-playwright-image.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fail=0
DG="sha256:$(printf 'a%.0s' $(seq 64))"
n=0
# row <want pass|fail> <label> <Makefile line> <lock playwright version, empty for none> [needle the message names]
row() {
  n=$((n+1)); D="$tmp/t$n"; mkdir -p "$D/docs-site"
  printf '%s\n' "$3" > "$D/Makefile"
  printf 'packages:\n\n  other@1.0.0:\n    x: y\n' > "$D/docs-site/pnpm-lock.yaml"
  for v in $4; do printf '\n  playwright@%s:\n    resolution: {integrity: x}\n' "$v" >> "$D/docs-site/pnpm-lock.yaml"; done
  OUT="$("$guard" "$D" 2>&1)"; RC=$?
  if [ "$1" = pass ] && [ "$RC" -eq 0 ]; then echo "ok   - $2"
  elif [ "$1" = fail ] && [ "$RC" -ne 0 ] && printf '%s' "$OUT" | grep -qF -- "${5:-check-playwright-image:}"; then echo "ok   - $2"
  else echo "FAIL - $2 (rc=$RC: $OUT)"; fail=1; fi
}
IMG="mcr.microsoft.com/playwright:v1.64.1-noble"
row pass "tag equals the lock, digest present"  "PLAYWRIGHT_IMAGE := $IMG@$DG" 1.64.1
row fail "tag differs from the lock"            "PLAYWRIGHT_IMAGE := $IMG@$DG" 1.65.0 "locks playwright 1.65.0"
row fail "no digest"                            "PLAYWRIGHT_IMAGE := $IMG" 1.64.1 "tag and digest"
row fail "short digest"                         "PLAYWRIGHT_IMAGE := $IMG@sha256:abc" 1.64.1 "tag and digest"
row fail "floating tag"                         "PLAYWRIGHT_IMAGE := mcr.microsoft.com/playwright:latest@$DG" 1.64.1 "tag and digest"
row fail "no assignment"                        "OTHER := x" 1.64.1 "exactly once"
row fail "lock has no playwright"               "PLAYWRIGHT_IMAGE := $IMG@$DG" "" "no playwright entry"
row fail "lock resolves several versions"       "PLAYWRIGHT_IMAGE := $IMG@$DG" "1.64.1 1.65.0" "several playwright versions"
# The in-image build must receive the deployment's origin and base: without them the container builds for the
# defaults while the host-side sync rewrote links for the real base.
cmd="$(make -n -C "$root" docs-site DOCS_SITE_IN_IMAGE=1 2>/dev/null | grep -- '-w ')"
# The host-mode browser step is a prerequisite of install, build and dev; image mode has none.
for t in docs-site-install docs-site docs-site-dev; do
  make -n -C "$root" "$t" DOCS_SITE_IN_IMAGE= 2>/dev/null | grep -q 'playwright install chromium' && echo "ok   - $t installs Chromium on the host" || { echo "FAIL - $t does not install Chromium on the host"; fail=1; }
  make -n -C "$root" "$t" DOCS_SITE_IN_IMAGE=1 2>/dev/null | grep -q 'playwright install' && { echo "FAIL - $t installs a browser in image mode"; fail=1; } || echo "ok   - $t installs no browser in image mode"
done
for v in DOCS_SITE DOCS_BASE; do
  case "$cmd" in *" -e $v "*) echo "ok   - the image build forwards $v" ;; *) echo "FAIL - the image build does not forward $v"; fail=1 ;; esac
done
# The release ref (DOCS_REF) reaches only the host-side content sync, so the image-mode recipe must run the sync on the
# host before the container build and must not run it inside the container.
plan="$(make -n -C "$root" docs-site DOCS_SITE_IN_IMAGE=1 2>/dev/null)"
sync_at="$(printf '%s\n' "$plan" | grep -n 'pnpm run sync' | head -1 | cut -d: -f1)"
run_at="$(printf '%s\n' "$plan" | grep -n -- '-w ' | head -1 | cut -d: -f1)"
if [ -n "$sync_at" ] && [ -n "$run_at" ] && [ "$sync_at" -lt "$run_at" ]; then echo "ok   - the content sync runs on the host before the container build"; else echo "FAIL - the content sync does not run on the host before the container build (sync at plan line '$sync_at', container build at '$run_at')"; fail=1; fi
case "$cmd" in *sync*) echo "FAIL - the container build runs the content sync"; fail=1 ;; *) echo "ok   - the container build does not run the content sync" ;; esac
"$guard"; [ $? -eq 0 ] && echo "ok   - the tree" || { echo "FAIL - the tree"; fail=1; }
exit "$fail"
