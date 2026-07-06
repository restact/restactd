#!/usr/bin/env bash
# test-update-mcp-pins.sh — fixture-driven dry-run test for update-mcp-pins.sh
# (no network access: it points --checksums-file at
# tools/testdata/checksums-fixture.txt and --pins-file at a scratch temp
# file). Run directly, or via `make plugins-check` (wired from lint-skills.sh).
#
# Exit: 0 all assertions passed; 1 a failure was reported (details on stderr).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
UPDATER="$REPO_ROOT/plugins/tools/update-mcp-pins.sh"
FIXTURE="$REPO_ROOT/plugins/tools/testdata/checksums-fixture.txt"
TAG="v9.9.9-fixture"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
PINS="$TMP/verbsmith-pins.env"

FAILURES=0
fail() {
  FAILURES=$((FAILURES + 1))
  printf 'FAIL  %s\n' "$1" >&2
}
pass() {
  printf 'ok    %s\n' "$1"
}

# --- 1. write mode: rewrites the pins file from the fixture -----------------
"$UPDATER" "$TAG" --checksums-file "$FIXTURE" --pins-file "$PINS" >/dev/null

if grep -qF 'VERBSMITH_RELEASE_TAG="v9.9.9-fixture"' "$PINS"; then
  pass "write mode: VERBSMITH_RELEASE_TAG set"
else
  fail "write mode: VERBSMITH_RELEASE_TAG missing/wrong in $PINS"
fi

declare -A EXPECT=(
  [SHA256_X86_64_UNKNOWN_LINUX_GNU]=8c7fcb6cd12fc4f6556b2dfe710a5009185908199818b03775a55fb7d2fe9ba8
  [SHA256_AARCH64_UNKNOWN_LINUX_GNU]=d188e75d11c4f62ca5aa6982c36ed8897389449846c727274aa0f6a88b7e6d6d
  [SHA256_X86_64_APPLE_DARWIN]=1072268572b070273b2919acaa7f616e311d02458ec641bab666509cc66a818b
  [SHA256_AARCH64_APPLE_DARWIN]=716000d64f841f85056da4ca4c733c14a69c0ac22064c75a4ab285861a5fad81
)
for var in "${!EXPECT[@]}"; do
  if grep -qF "${var}=\"${EXPECT[$var]}\"" "$PINS"; then
    pass "write mode: $var"
  else
    fail "write mode: $var not '${EXPECT[$var]}' in $PINS"
  fi
done

if [ -x "$PINS" ] || [ ! -f "$PINS" ]; then
  fail "write mode: pins file not a regular file at $PINS"
fi

# --- 2. --check positive: freshly written pins file matches the fixture -----
if "$UPDATER" "$TAG" --check --checksums-file "$FIXTURE" --pins-file "$PINS" >/dev/null 2>"$TMP/check-ok.err"; then
  pass "--check: matches (exit 0)"
else
  fail "--check: expected exit 0 on a matching pins file; stderr: $(cat "$TMP/check-ok.err")"
fi

# --- 3. --check negative: a hand-edited (stale) sha is caught ---------------
sed 's/^SHA256_X86_64_UNKNOWN_LINUX_GNU=.*/SHA256_X86_64_UNKNOWN_LINUX_GNU="0000000000000000000000000000000000000000000000000000000000000000"/' \
  "$PINS" >"$TMP/stale-pins.env"

if "$UPDATER" "$TAG" --check --checksums-file "$FIXTURE" --pins-file "$TMP/stale-pins.env" >/dev/null 2>"$TMP/check-stale.err"; then
  fail "--check: expected nonzero exit on a stale sha, got 0"
else
  pass "--check: detects a stale sha (nonzero exit)"
fi

# --- 4. fails loudly on an unknown/missing target ---------------------------
grep -v 'aarch64-apple-darwin' "$FIXTURE" >"$TMP/missing-target.txt"
if "$UPDATER" "$TAG" --checksums-file "$TMP/missing-target.txt" --pins-file "$TMP/missing.env" \
  >/dev/null 2>"$TMP/missing.err"; then
  fail "write mode: expected nonzero exit when a known target is absent from checksums.txt"
elif ! grep -q 'no entry for' "$TMP/missing.err"; then
  fail "write mode: missing-target error message not as expected: $(cat "$TMP/missing.err")"
else
  pass "write mode: fails loudly on a missing target"
fi

# --- 5. fails loudly on a malformed checksums line --------------------------
printf 'not-a-sha  verbsmith-%s-x86_64-unknown-linux-gnu.tar.gz\n' "$TAG" >"$TMP/malformed.txt"
if "$UPDATER" "$TAG" --checksums-file "$TMP/malformed.txt" --pins-file "$TMP/malformed.env" \
  >/dev/null 2>"$TMP/malformed.err"; then
  fail "write mode: expected nonzero exit on a malformed checksums.txt line"
elif ! grep -q 'not a sha256sum line' "$TMP/malformed.err"; then
  fail "write mode: malformed-line error message not as expected: $(cat "$TMP/malformed.err")"
else
  pass "write mode: fails loudly on a malformed line"
fi

if [ "$FAILURES" -gt 0 ]; then
  echo "test-update-mcp-pins: $FAILURES failure(s)" >&2
  exit 1
fi
echo "test-update-mcp-pins: all checks passed"
