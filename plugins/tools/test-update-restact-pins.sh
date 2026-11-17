#!/usr/bin/env bash
# test-update-restact-pins.sh — fixture-driven dry-run test for update-restact-pins.sh
# (no network access: it points --checksums-file at
# tools/testdata/checksums-fixture.txt and --pins-file at a scratch temp
# file). Run directly, or via `make plugins-check` (wired from lint-skills.sh).
#
# Exit: 0 all assertions passed; 1 a failure was reported (details on stderr).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
UPDATER="$REPO_ROOT/plugins/tools/update-restact-pins.sh"
FIXTURE="$REPO_ROOT/plugins/tools/testdata/checksums-fixture.txt"
TAG="v9.9.9-fixture"
REV="0123456789abcdef0123456789abcdef01234567"

# shellcheck source=lib-install-lines.sh
# shellcheck source-path=SCRIPTDIR
. "$REPO_ROOT/plugins/tools/lib-install-lines.sh"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/test-update-restact-pins.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT
PINS="$TMP/restact-pins.env"

FAILURES=0
fail() {
  FAILURES=$((FAILURES + 1))
  printf 'FAIL  %s\n' "$1" >&2
}
pass() {
  printf 'ok    %s\n' "$1"
}

# --- 1. write mode: rewrites the pins file from the fixture -----------------
"$UPDATER" "$TAG" --rev "$REV" --checksums-file "$FIXTURE" --pins-file "$PINS" >/dev/null

if grep -qF 'RESTACT_MCP_RELEASE_TAG="v9.9.9-fixture"' "$PINS"; then
  pass "write mode: RESTACT_MCP_RELEASE_TAG set"
else
  fail "write mode: RESTACT_MCP_RELEASE_TAG missing/wrong in $PINS"
fi
if grep -qF "RESTACT_MCP_RELEASE_REV=\"$REV\"" "$PINS"; then
  pass "write mode: RESTACT_MCP_RELEASE_REV set from --rev"
else
  fail "write mode: RESTACT_MCP_RELEASE_REV missing/wrong in $PINS"
fi

declare -A EXPECT=(
  [SHA256_X86_64_UNKNOWN_LINUX_GNU]=8c7fcb6cd12fc4f6556b2dfe710a5009185908199818b03775a55fb7d2fe9ba8
  [SHA256_AARCH64_UNKNOWN_LINUX_GNU]=d188e75d11c4f62ca5aa6982c36ed8897389449846c727274aa0f6a88b7e6d6d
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
if "$UPDATER" "$TAG" --rev "$REV" --check --checksums-file "$FIXTURE" --pins-file "$PINS" >/dev/null 2>"$TMP/check-ok.err"; then
  pass "--check: matches (exit 0)"
else
  fail "--check: expected exit 0 on a matching pins file; stderr: $(cat "$TMP/check-ok.err")"
fi

# --- 3. --check negative: a hand-edited (stale) sha is caught ---------------
sed 's/^SHA256_X86_64_UNKNOWN_LINUX_GNU=.*/SHA256_X86_64_UNKNOWN_LINUX_GNU="0000000000000000000000000000000000000000000000000000000000000000"/' \
  "$PINS" >"$TMP/stale-pins.env"

if "$UPDATER" "$TAG" --rev "$REV" --check --checksums-file "$FIXTURE" --pins-file "$TMP/stale-pins.env" >/dev/null 2>"$TMP/check-stale.err"; then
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
printf 'not-a-sha  restact-%s-x86_64-unknown-linux-gnu.tar.gz\n' "$TAG" >"$TMP/malformed.txt"
if "$UPDATER" "$TAG" --checksums-file "$TMP/malformed.txt" --pins-file "$TMP/malformed.env" \
  >/dev/null 2>"$TMP/malformed.err"; then
  fail "write mode: expected nonzero exit on a malformed checksums.txt line"
elif ! grep -q 'not a sha256sum line' "$TMP/malformed.err"; then
  fail "write mode: malformed-line error message not as expected: $(cat "$TMP/malformed.err")"
else
  pass "write mode: fails loudly on a malformed line"
fi

# --- 6. gh PATH-shim: exercises the `gh` happy path end-to-end -------------
# (regression test for the `fetch_checksums` same-file `mv` bug: `gh release
# download --dir "$dest_dir"` already writes `$dest_dir/checksums.txt`, which
# IS `dest` for every real caller — the old code's unconditional `mv` of a
# file onto itself failed and, under `set -e`, killed the whole script after
# a successful download.) Faked via a PATH shim (following
# test-restact-bootstrap.sh's stub pattern): a fake `gh` executable ahead of
# the real PATH that "downloads" by copying the fixture checksums.txt into
# whatever `--dir` it's told, so no network call happens and `command -v gh`
# still resolves to something.
GHBIN="$TMP/ghbin"
mkdir -p "$GHBIN"
cat >"$GHBIN/gh" <<STUB
#!/usr/bin/env bash
# Simulates: gh release download <tag> --repo <repo> --pattern checksums.txt --dir <dir> --clobber,
# and gh api repos/<repo>/commits/<tag> --jq .sha (the tag's commit).
if [ "\$1" = api ]; then
  case "\$2" in repos/example/example/commits/$TAG) echo fedcba9876543210fedcba9876543210fedcba98; exit 0 ;; esac
  exit 1
fi
dir=""
prev=""
for a in "\$@"; do
  [ "\$prev" = "--dir" ] && dir="\$a"
  prev="\$a"
done
[ -n "\$dir" ] || { echo "gh stub: no --dir given: \$*" >&2; exit 1; }
mkdir -p "\$dir"
cp "$FIXTURE" "\$dir/checksums.txt"
exit 0
STUB
chmod +x "$GHBIN/gh"

GH_PINS="$TMP/gh-pins.env"
if out="$(PATH="$GHBIN:$PATH" "$UPDATER" "$TAG" --repo example/example --pins-file "$GH_PINS" 2>"$TMP/gh.err")"; then
  if grep -qF "RESTACT_MCP_RELEASE_TAG=\"$TAG\"" "$GH_PINS" \
    && grep -qF 'SHA256_X86_64_UNKNOWN_LINUX_GNU="8c7fcb6cd12fc4f6556b2dfe710a5009185908199818b03775a55fb7d2fe9ba8"' "$GH_PINS"; then
    pass "gh PATH-shim: happy path fetches via gh and writes the pins file"
    if grep -qF 'RESTACT_MCP_RELEASE_REV="fedcba9876543210fedcba9876543210fedcba98"' "$GH_PINS"; then
      pass "gh PATH-shim: with no --rev, the tag's commit comes from the GitHub API"
    else
      fail "gh PATH-shim: RESTACT_MCP_RELEASE_REV is not the API's commit: $(cat "$GH_PINS")"
    fi
  else
    fail "gh PATH-shim: pins file missing expected content: $(cat "$GH_PINS" 2>/dev/null)"
  fi
else
  fail "gh PATH-shim: expected exit 0 (gh path succeeds, no same-file mv failure); stdout: $out; stderr: $(cat "$TMP/gh.err")"
fi

# --- 10. a multi-product release (restact#485): only the exact restact-<tag>-<target> lines count ---
# The release ships restactd, restactd-full, restact and restact-conformance for each target, plus the
# runners tarball, in one checksums.txt. The pins are for `restact` alone: a decoy whose name merely
# starts or ends like the wanted asset must never be picked.
MULTI="$REPO_ROOT/plugins/tools/testdata/checksums-release-fixture.txt"
MPINS="$TMP/multi-pins.env"
if "$UPDATER" v0.1.0 --rev "$REV" --checksums-file "$MULTI" --pins-file "$MPINS" >/dev/null 2>"$TMP/multi.err"; then
  for pair in \
    SHA256_X86_64_UNKNOWN_LINUX_GNU=bf78b8b091919bc138203e11c488f9c781dd5f62022087671a81cca763d0d382 \
    SHA256_AARCH64_UNKNOWN_LINUX_GNU=20666d93ffdcf21f6045d5137024684fd8ecfc8a1c99f1d730763736823822c2 \
    SHA256_AARCH64_APPLE_DARWIN=7ac34f7b3337af739666bab6b8c77da5dd2284208d0103accac3908fb347f0d0; do
    if grep -qF "${pair%%=*}=\"${pair#*=}\"" "$MPINS"; then
      pass "multi-product checksums: ${pair%%=*} is the restact asset's digest, not a decoy's"
    else
      fail "multi-product checksums: ${pair%%=*} wrong in $(cat "$MPINS")"
    fi
  done
else
  fail "multi-product checksums: updater failed: $(cat "$TMP/multi.err")"
fi
# restact's own lines removed, decoys left: the updater must fail rather than pick restactd / restact-conformance.
grep -vE '  restact-v0\.1\.0-' "$MULTI" >"$TMP/multi-nobin.txt"
if "$UPDATER" v0.1.0 --rev "$REV" --checksums-file "$TMP/multi-nobin.txt" --pins-file "$TMP/multi-nobin-pins.env" >/dev/null 2>"$TMP/multi-nobin.err"; then
  fail "multi-product checksums without a restact asset: expected a failure, the updater succeeded"
elif grep -q 'no entry for' "$TMP/multi-nobin.err"; then
  pass "multi-product checksums without a restact asset: fails with 'no entry for', never picks a decoy"
else
  fail "multi-product checksums without a restact asset: failed for the wrong reason: $(cat "$TMP/multi-nobin.err")"
fi

# --- 11. the rev: an unresolvable tag, or a --rev that is not a commit id, fails ---
NOGH="$TMP/nogh"
mkdir -p "$NOGH"
printf '#!/usr/bin/env bash\nexit 1\n' >"$NOGH/gh"; chmod +x "$NOGH/gh"
printf '#!/usr/bin/env bash\nexit 128\n' >"$NOGH/git"; chmod +x "$NOGH/git"   # no ls-remote either
if PATH="$NOGH:$PATH" "$UPDATER" "$TAG" --repo example/example --checksums-file "$FIXTURE" --pins-file "$TMP/norev.env" >/dev/null 2>"$TMP/norev.err"; then
  fail "unresolvable tag with no --rev: expected a failure, the updater wrote $(cat "$TMP/norev.env")"
elif grep -q -- 'pass --rev' "$TMP/norev.err" && [ ! -e "$TMP/norev.env" ]; then
  pass "unresolvable tag with no --rev: fails, names --rev, writes nothing"
else
  fail "unresolvable tag with no --rev: wrong failure: $(cat "$TMP/norev.err")"
fi
# No gh: `git ls-remote` answers, and an annotated tag's peeled ^{} line (the commit) wins
# over the tag object's own id.
LSR="$TMP/lsremote"
mkdir -p "$LSR"
cp "$NOGH/gh" "$LSR/gh"
cat >"$LSR/git" <<'STUB'
#!/usr/bin/env bash
[ "$1" = ls-remote ] || exit 128
printf '%s\trefs/tags/%s\n' 1111111111111111111111111111111111111111 "${3#refs/tags/}"
printf '%s\trefs/tags/%s^{}\n' 2222222222222222222222222222222222222222 "${3#refs/tags/}"
STUB
chmod +x "$LSR/git"
if PATH="$LSR:$PATH" "$UPDATER" "$TAG" --repo example/example --checksums-file "$FIXTURE" --pins-file "$TMP/lsr.env" >/dev/null 2>"$TMP/lsr.err" \
  && grep -qF 'RESTACT_MCP_RELEASE_REV="2222222222222222222222222222222222222222"' "$TMP/lsr.env"; then
  pass "no gh: the rev comes from git ls-remote, the annotated tag's peeled commit"
else
  fail "ls-remote rev: expected 2222…, got $(cat "$TMP/lsr.env" 2>/dev/null) (stderr: $(cat "$TMP/lsr.err"))"
fi
if "$UPDATER" "$TAG" --rev main --checksums-file "$FIXTURE" --pins-file "$TMP/badrev.env" >/dev/null 2>"$TMP/badrev.err"; then
  fail "--rev main: expected a failure (a branch name is not a commit id)"
elif grep -q '40-character commit' "$TMP/badrev.err" && [ ! -e "$TMP/badrev.env" ]; then
  pass "--rev that is not a 40-character commit id is refused, and nothing is written"
else
  fail "--rev main: wrong failure: $(cat "$TMP/badrev.err")"
fi

# --- 12. the install lines in the plugin docs follow the tag ---------------------
# The updater finds its tree from its own location, so it runs from a scratch copy of the
# plugin docs: the real files are never touched.
mk_tree() { # <name> -> $TMP/<name>/ holding plugins/tools/<updater>, every plugins/**/*.md and an empty pins file
  local t="$TMP/$1"
  mkdir -p "$t/plugins/tools" "$t/plugins/restact-client/mcp"
  cp "$UPDATER" "$REPO_ROOT/plugins/tools/lib-install-lines.sh" "$t/plugins/tools/"
  (cd "$REPO_ROOT" && git ls-files 'plugins/*.md' | while IFS= read -r f; do mkdir -p "$t/$(dirname "$f")"; cp "$f" "$t/$f"; done)
  cp "$REPO_ROOT/plugins/restact-client/mcp/restact-pins.env" "$t/plugins/restact-client/mcp/"
}
tree_problems() { install_line_problems "$TMP/$1/plugins" "$TMP/$1/plugins/restact-client/mcp/restact-pins.env"; }
mk_tree up1
UP1="$TMP/up1/plugins/tools/update-restact-pins.sh"
"$UP1" "$TAG" --rev "$REV" --checksums-file "$FIXTURE" >/dev/null 2>"$TMP/up1.err" || true
if [ -z "$(tree_problems up1)" ] && [ "$(find "$TMP/up1/plugins" -name '*.md' -exec cat {} + | grep -c -- "--tag $TAG")" -ge 5 ] \
  && [ "$(grep -c "^RESTACT_MCP_RELEASE_TAG=\"$TAG\"" "$TMP/up1/plugins/restact-client/mcp/restact-pins.env")" = 1 ]; then
  pass "write mode: every cargo install line in the docs is pinned to --tag $TAG"
else
  fail "write mode: the docs' install lines are not all pinned to --tag $TAG after the run: $(tree_problems up1 | head -3) (stderr: $(cat "$TMP/up1.err"))"
fi
# Only the install lines change: removing the added flag restores each doc byte for byte.
same=1
while IFS= read -r f; do
  rel="${f#"$TMP/up1/"}"
  if ! diff -q <(sed "s/ --tag $TAG//g" "$f") "$REPO_ROOT/$rel" >/dev/null; then same=0; echo "changed beyond the install lines: $rel" >&2; fi
done < <(find "$TMP/up1/plugins" -name '*.md' | sort)
if [ "$same" = 1 ] && [ "$(find "$TMP/up1/plugins" -name '*.md' -exec cat {} + | grep -c -- "--tag $TAG")" -ge 1 ]; then
  pass "write mode: the docs differ from the originals only by the added --tag"
else
  fail "write mode: the docs were not rewritten, or changed beyond the install lines"
fi
mkdir -p "$TMP/up1-snap" && cp -r "$TMP/up1/plugins" "$TMP/up1-snap/"
"$UP1" "$TAG" --rev "$REV" --checksums-file "$FIXTURE" >/dev/null 2>&1 || true
if diff -r "$TMP/up1-snap/plugins" "$TMP/up1/plugins" >/dev/null && [ -n "$(find "$TMP/up1/plugins" -name '*.md' -exec grep -l -- "--tag $TAG" {} +)" ]; then
  pass "write mode: a second run changes nothing"
else
  fail "write mode: a second run changed files, or the first never pinned them"
fi
if "$UP1" "$TAG" --check --rev "$REV" --checksums-file "$FIXTURE" >/dev/null 2>"$TMP/up1c.err"; then
  pass "--check passes after the rewrite"
else
  fail "--check failed after the rewrite: $(cat "$TMP/up1c.err")"
fi
# An already-tagged line is retagged, not given a second --tag.
mk_tree up2
find "$TMP/up2/plugins" -name '*.md' -exec sed -i 's/cargo install --locked --git/cargo install --locked --tag v0.0.1 --git/' {} +
"$TMP/up2/plugins/tools/update-restact-pins.sh" "$TAG" --rev "$REV" --checksums-file "$FIXTURE" >/dev/null 2>&1 || true
if [ -z "$(tree_problems up2)" ] && ! find "$TMP/up2/plugins" -name '*.md' -exec grep -l -- 'v0.0.1' {} + >/dev/null; then
  pass "write mode: an existing --tag is replaced, never doubled"
else
  fail "write mode: an existing --tag was not replaced cleanly: $(tree_problems up2 | head -3)"
fi
# Pins already current but a line unpinned (or stale): --check must name it and fail.
mk_tree up3
cp "$TMP/up1/plugins/restact-client/mcp/restact-pins.env" "$TMP/up3/plugins/restact-client/mcp/"
if "$TMP/up3/plugins/tools/update-restact-pins.sh" "$TAG" --check --rev "$REV" --checksums-file "$FIXTURE" >/dev/null 2>"$TMP/up3.err"; then
  fail "--check passed with current pins but unpinned install lines in the docs"
elif grep -q -- '--tag' "$TMP/up3.err"; then
  pass "--check fails, naming --tag, when a docs install line does not match"
else
  fail "--check failed for the wrong reason: $(cat "$TMP/up3.err")"
fi

if [ "$FAILURES" -gt 0 ]; then
  echo "test-update-restact-pins: $FAILURES failure(s)" >&2
  exit 1
fi
echo "test-update-restact-pins: all checks passed"
