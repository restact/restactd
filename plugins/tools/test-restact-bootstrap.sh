#!/usr/bin/env bash
# test-restact-bootstrap.sh — fixture-driven, network-free tests for the
# restact-client plugin's MCP bootstrap decision logic
# (mcp/restact-bootstrap.sh): which branch it takes (RESTACT_MCP_BOOTSTRAP_BIN
# short-circuit / cached release / pinned download / cargo fallback) and that
# it never `exec`s a binary that failed sha256 verification.
#
# `curl`/`cargo`/`uname` are faked via a PATH shim (scripts under a scratch
# bin/ dir, prepended to PATH) so no real network call or Rust build ever
# happens and the target platform is deterministic regardless of the host
# this runs on. Each scenario gets its own scratch copy of the bootstrap
# script + a scenario-specific restact-pins.env (never the real one).
#
# Run directly, or via `make plugins-check` (wired from tools/lint-skills.sh).
#
# Exit: 0 all assertions passed; 1 a failure was reported (details on stderr).
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BOOTSTRAP_SRC="$REPO_ROOT/plugins/restact-client/mcp/restact-bootstrap.sh"
# shellcheck source=testlib-install-rules.sh
# shellcheck source-path=SCRIPTDIR
. "$REPO_ROOT/plugins/tools/testlib-install-rules.sh"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/test-restact-bootstrap.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

FAILURES=0
fail() { FAILURES=$((FAILURES + 1)); printf 'FAIL  %s\n' "$1" >&2; }
pass() { printf 'ok    %s\n' "$1"; }

[ -f "$BOOTSTRAP_SRC" ] || { echo "error: bootstrap script not found: $BOOTSTRAP_SRC" >&2; exit 1; }

# --- a fully-controlled PATH: only our stubs + core utils, never the real
# --- network or a real cargo/rustup toolchain -------------------------------
STUBBIN="$TMP/stubbin"
mkdir -p "$STUBBIN"
STUB_PATH="$STUBBIN:/usr/bin:/bin"

# uname: reports a deterministic, controllable (os, arch) pair regardless of
# the host actually running this test.
cat >"$STUBBIN/uname" <<'STUB'
#!/usr/bin/env bash
case "$1" in
  -s) printf '%s\n' "${FAKE_UNAME_S:-Linux}" ;;
  -m) printf '%s\n' "${FAKE_UNAME_M:-x86_64}" ;;
  *) /usr/bin/uname "$@" ;;
esac
STUB
chmod +x "$STUBBIN/uname"

# sysctl: only `-n sysctl.proc_translated` matters (Rosetta detection). Prints
# $FAKE_SYSCTL_OUT (nothing when unset) and exits $FAKE_SYSCTL_RC (default 0),
# so a test can model 1, 0, a missing key (empty + failure) or a broken sysctl.
cat >"$STUBBIN/sysctl" <<'STUB'
#!/usr/bin/env bash
[ -n "${FAKE_SYSCTL_OUT:-}" ] && printf '%s\n' "$FAKE_SYSCTL_OUT"
exit "${FAKE_SYSCTL_RC:-0}"
STUB
chmod +x "$STUBBIN/sysctl"

# curl: never touches the network. Honors "-o <path>" by writing
# $CURL_FIXTURE_CONTENT there; records every invocation to $CURL_LOG; fails
# with a curl-like exit code when $CURL_SHOULD_FAIL=1 (simulated download
# failure, e.g. a 404 or network error).
cat >"$STUBBIN/curl" <<'STUB'
#!/usr/bin/env bash
[ -n "${CURL_LOG:-}" ] && printf 'curl %s\n' "$*" >>"$CURL_LOG"
if [ "${CURL_SHOULD_FAIL:-0}" = "1" ]; then
  echo "curl: simulated download failure" >&2
  exit 22
fi
out="" prev="" url=""
# The unauthenticated public release URL fails unless $CURL_PUBLIC_OK=1, so the
# gh and token scenarios exercise the fallbacks behind it.
for a in "$@"; do
  case "$a" in */releases/download/*) [ "${CURL_PUBLIC_OK:-0}" = "1" ] || { echo "curl: (22) 404" >&2; exit 22; } ;; esac
done
for a in "$@"; do
  [ "$prev" = "-o" ] && out="$a"
  case "$a" in https://*) url="$a" ;; esac
  prev="$a"
done
# GitHub API (token fallback path): release JSON on stdout, asset bytes via -o.
case "$url" in
  */releases/tags/*)
    printf '{"assets":[{"name":"%s","id":4242}]}' "${CURL_ASSET_NAME:-nope}"
    exit 0 ;;
esac
[ -n "$out" ] && printf '%s' "${CURL_FIXTURE_CONTENT:-not-a-real-tarball}" >"$out"
exit 0
STUB
chmod +x "$STUBBIN/curl"

# gh: stands in for the real /usr/bin/gh (never touches the network or the
# user's credentials). `gh release download TAG --repo R --pattern P --dir D`
# writes $CURL_FIXTURE_CONTENT to D/P and logs to $GH_LOG; fails when
# $GH_SHOULD_FAIL=1.
cat >"$STUBBIN/gh" <<'STUB'
#!/usr/bin/env bash
[ -n "${GH_LOG:-}" ] && printf 'gh %s\n' "$*" >>"$GH_LOG"
if [ "${GH_SHOULD_FAIL:-0}" = "1" ]; then
  echo "gh: simulated failure" >&2
  exit 1
fi
pat="" dir="" prev=""
for a in "$@"; do
  [ "$prev" = "--pattern" ] && pat="$a"
  [ "$prev" = "--dir" ] && dir="$a"
  prev="$a"
done
if [ -n "${CURL_FIXTURE_FILE:-}" ]; then
  cp "$CURL_FIXTURE_FILE" "$dir/$pat"   # a real (binary) tarball; a shell variable cannot hold its NUL bytes
else
  printf '%s' "${CURL_FIXTURE_CONTENT:-not-a-real-tarball}" >"$dir/$pat"
fi
exit 0
STUB
chmod +x "$STUBBIN/gh"

# cargo: never builds anything real. Records every invocation to $CARGO_LOG;
# on success (the default) it drops a fake `restact` executable at
# <--root>/bin/restact — the "binary" cargo_fallback then execs — so we can
# observe the fallback actually completed. $CARGO_SHOULD_FAIL=1 simulates a
# failed install.
cat >"$STUBBIN/cargo" <<'STUB'
#!/usr/bin/env bash
[ -n "${CARGO_LOG:-}" ] && printf 'cargo %s [CARGO_NET_GIT_FETCH_WITH_CLI=%s]\n' "$*" "${CARGO_NET_GIT_FETCH_WITH_CLI:-}" >>"$CARGO_LOG"
if [ "${CARGO_SHOULD_FAIL:-0}" = "1" ]; then
  echo "cargo: simulated install failure" >&2
  exit 1
fi
root="" prev=""
for a in "$@"; do
  [ "$prev" = "--root" ] && root="$a"
  prev="$a"
done
if [ -n "$root" ]; then
  mkdir -p "$root/bin"
  cat >"$root/bin/restact" <<'BIN'
#!/usr/bin/env bash
echo "cargo-fallback-restact-ran $*"
BIN
  chmod +x "$root/bin/restact"
  # Cargo's install metadata names the git source with the commit it built, `#<sha>`.
  if [ -n "${FAKE_HEAD_SHA:-}" ]; then
    printf '{"installs":{"restact 0.1.0 (git+https://github.com/restact/restactd#%s)":{"bins":["restact"]}}}\n' "$FAKE_HEAD_SHA" >"$root/.crates2.json"
    printf '[v1]\n"restact 0.1.0 (git+https://github.com/restact/restactd#%s)" = ["restact"]\n' "$FAKE_HEAD_SHA" >"$root/.crates.toml"
  fi
fi
exit 0
STUB
chmod +x "$STUBBIN/cargo"

# scratch_bootstrap <scenario-name> -> path to a private copy of the
# bootstrap script (sibling of a scenario-local restact-pins.env, so
# scenarios never share or mutate the real pins file).
scratch_bootstrap() {
  local dir="$TMP/$1/mcp"
  mkdir -p "$dir"
  cp "$BOOTSTRAP_SRC" "$dir/restact-bootstrap.sh"
  chmod +x "$dir/restact-bootstrap.sh"
  printf '%s' "$dir/restact-bootstrap.sh"
}

# write_pins <dir> <tag> [sha] [rev]  — a pins.env fixture with the SAME sha for
# all three targets (tests fix the platform to x86_64-unknown-linux-gnu via
# FAKE_UNAME_S/M, so only that one is ever consulted).
write_pins() {
  local dir="$1" tag="$2" sha="${3:-}" rev="${4:-}"
  cat >"$dir/restact-pins.env" <<EOF
RESTACT_MCP_RELEASE_TAG="$tag"
RESTACT_MCP_RELEASE_REV="$rev"
SHA256_X86_64_UNKNOWN_LINUX_GNU="$sha"
SHA256_AARCH64_UNKNOWN_LINUX_GNU="$sha"
SHA256_AARCH64_APPLE_DARWIN="$sha"
EOF
}

# A fresh, private cache root per scenario (never the real
# ~/.cache/restact/restact) — so "cache hit" fixtures are exact and
# scenarios can't see each other's downloads.
fresh_cache_home() {
  local d="$TMP/$1/cache"
  mkdir -p "$d"
  printf '%s' "$d"
}

# ============================================================================
# 1. RESTACT_MCP_BOOTSTRAP_BIN short-circuit — exec's it directly, no pins file
#    needed at all (the sibling restact-pins.env is never even read).
# ============================================================================
S1="$(scratch_bootstrap s1-shortcircuit)"
FAKE_BIN="$TMP/s1-shortcircuit/fake-restact"
cat >"$FAKE_BIN" <<'BIN'
#!/usr/bin/env bash
echo "short-circuit-ran $*"
BIN
chmod +x "$FAKE_BIN"
rm -f "$(dirname "$S1")/restact-pins.env"   # prove it's never consulted

out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" RESTACT_MCP_BOOTSTRAP_BIN="$FAKE_BIN" "$S1" mcp 2>"$TMP/s1.err")"
if [ "$out" = "short-circuit-ran mcp" ]; then
  pass "RESTACT_MCP_BOOTSTRAP_BIN short-circuit execs the override directly"
else
  fail "RESTACT_MCP_BOOTSTRAP_BIN short-circuit: expected 'short-circuit-ran mcp', got '$out' (stderr: $(cat "$TMP/s1.err"))"
fi

# Non-executable override -> clear failure, not a confusing exec error.
NOT_EXEC="$TMP/s1-shortcircuit/not-executable"
: >"$NOT_EXEC"
if env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" RESTACT_MCP_BOOTSTRAP_BIN="$NOT_EXEC" "$S1" mcp >/dev/null 2>"$TMP/s1b.err"; then
  fail "RESTACT_MCP_BOOTSTRAP_BIN pointing at a non-executable file should fail"
else
  if grep -q "not an executable file" "$TMP/s1b.err"; then
    pass "RESTACT_MCP_BOOTSTRAP_BIN pointing at a non-executable file fails with a clear stderr message"
  else
    fail "expected a clear stderr diagnostic, got: $(cat "$TMP/s1b.err")"
  fi
fi

# ============================================================================
# 2. Empty RESTACT_MCP_RELEASE_TAG -> cargo fallback, WITHOUT ever calling curl
#    (nothing to download yet), pinned to no --tag (plain HEAD).
# ============================================================================
S2="$(scratch_bootstrap s2-emptytag)"
write_pins "$(dirname "$S2")" ""
CACHE2="$(fresh_cache_home s2-emptytag)"
CARGO_LOG2="$TMP/s2-cargo.log"
CURL_LOG2="$TMP/s2-curl.log"

out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE2" \
  CARGO_LOG="$CARGO_LOG2" CURL_LOG="$CURL_LOG2" \
  FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 \
  "$S2" mcp 2>"$TMP/s2.err")"

if [ "$out" = "cargo-fallback-restact-ran mcp" ]; then
  pass "empty RESTACT_MCP_RELEASE_TAG falls back to cargo install --git and execs the result"
else
  fail "empty-tag cargo fallback: expected 'cargo-fallback-restact-ran mcp', got '$out' (stderr: $(cat "$TMP/s2.err"))"
fi
if [ -f "$CURL_LOG2" ]; then
  fail "empty-tag cargo fallback: curl should never be invoked (nothing to download), but it was: $(cat "$CURL_LOG2")"
else
  pass "empty-tag cargo fallback: curl was never invoked"
fi
if grep -q 'several minutes' "$TMP/s2.err" && ! grep -q '30s' "$TMP/s2.err"; then
  pass "cargo fallback warns a cold build takes several minutes"
else
  fail "cargo fallback should say 'several minutes' (not ~30s), stderr: $(cat "$TMP/s2.err")"
fi
if [ -f "$CARGO_LOG2" ] && ! grep -q -- '--tag' "$CARGO_LOG2"; then
  pass "empty-tag cargo fallback: cargo install omits --tag (plain HEAD)"
else
  fail "empty-tag cargo fallback: expected a --tag-less cargo invocation, got: $(cat "$CARGO_LOG2" 2>/dev/null)"
fi
# The package installed is `restact` (the CLI with its default features, which carry the bridge), the
# last argument before the log's trailing marker, and never the retired bridge package.
if [ -f "$CARGO_LOG2" ] && grep -q -- ' --locked ' "$CARGO_LOG2"; then
  pass "empty-tag cargo fallback: cargo install --locked builds the committed Cargo.lock"
else
  fail "empty-tag cargo fallback: expected cargo install --locked, got: $(cat "$CARGO_LOG2" 2>/dev/null)"
fi
if [ -f "$CARGO_LOG2" ] && grep -q -- "--root [^ ]*/cargo-install/head " "$CARGO_LOG2"; then
  pass "empty-tag cargo fallback: the install is cached under cargo-install/head"
else
  fail "empty-tag cargo fallback: expected --root .../cargo-install/head, got: $(cat "$CARGO_LOG2" 2>/dev/null)"
fi
if [ -f "$CARGO_LOG2" ] && grep -qE '^cargo install .* restact \[CARGO_NET' "$CARGO_LOG2" \
  && ! grep -q 'restact''-mcp' "$CARGO_LOG2" && ! grep -q -- '--no-default-features' "$CARGO_LOG2"; then
  pass "empty-tag cargo fallback: installs the package restact with its default features"
else
  fail "empty-tag cargo fallback: expected 'cargo install ... restact' (default features), got: $(cat "$CARGO_LOG2" 2>/dev/null)"
fi

REV_PINNED="4444444444444444444444444444444444444444"

# ============================================================================
# 2b. An unpinned HEAD build is never reused silently: every launch, the first
#     build and each reuse, prints one stderr line naming it unpinned HEAD, the
#     commit and the build date, and how to rebuild. stdout stays the child's.
# ============================================================================
HEADSHA="3333333333333333333333333333333333333333"
S2B="$(scratch_bootstrap s2b-headwarn)"
write_pins "$(dirname "$S2B")" ""
CACHE2B="$(fresh_cache_home s2b-headwarn)"
CARGO_LOG2B="$TMP/s2b-cargo.log"
for launch in 1 2; do
  out2b="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE2B" \
    CARGO_LOG="$CARGO_LOG2B" FAKE_HEAD_SHA="$HEADSHA" FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 \
    "$S2B" mcp 2>"$TMP/s2b-$launch.err")"
  err2b="$(cat "$TMP/s2b-$launch.err")"
  if [ "$out2b" = "cargo-fallback-restact-ran mcp" ]; then
    pass "unpinned HEAD launch $launch: stdout is only the child's"
  else
    fail "unpinned HEAD launch $launch: stdout was '$out2b'"
  fi
  warn="$(grep -iE '^restact-bootstrap:.*unpinned' "$TMP/s2b-$launch.err" || true)"
  if [ -n "$warn" ] && grep -qF "$HEADSHA" <<<"$warn" && grep -qE '[0-9]{4}-[0-9]{2}-[0-9]{2}' <<<"$warn"; then
    pass "unpinned HEAD launch $launch: stderr line names unpinned HEAD, the commit and a build date"
  else
    fail "unpinned HEAD launch $launch: expected one restact-bootstrap: line with 'unpinned', $HEADSHA and a YYYY-MM-DD date, stderr: $err2b"
  fi
  if grep -iE '^restact-bootstrap:.*(delete|remove)' "$TMP/s2b-$launch.err" | grep -q 'cargo-install/head'; then
    pass "unpinned HEAD launch $launch: stderr says to delete the cargo-install/head dir to rebuild"
  else
    fail "unpinned HEAD launch $launch: expected a line telling how to rebuild (delete cargo-install/head), stderr: $err2b"
  fi
  if grep -qF "$HEADSHA" <<<"$out2b"; then
    fail "unpinned HEAD launch $launch: the commit leaked onto stdout"
  fi
done
if [ "$(grep -c '^cargo install' "$CARGO_LOG2B")" = 1 ] && grep -q 'reusing previously' "$TMP/s2b-2.err"; then
  pass "unpinned HEAD: the second launch reused the cached build (the warning above came from a reuse)"
else
  fail "unpinned HEAD: expected one cargo install and a reuse on launch 2, got: $(cat "$CARGO_LOG2B"); $(cat "$TMP/s2b-2.err")"
fi
# Losing the stamp must not lose the commit: cargo's own install metadata still names it.
head_root="$(find "$CACHE2B" -type d -path '*/cargo-install/head' | head -n 1)"
for loss in deleted emptied; do
  while IFS= read -r f; do
    if [ "$loss" = deleted ]; then rm -f "$f"; else : >"$f"; fi
  done < <(find "$head_root" -maxdepth 1 -type f ! -name '.crates*' ! -path "$head_root/bin/*")
  out2b="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE2B" \
    CARGO_LOG="$CARGO_LOG2B" FAKE_HEAD_SHA="$HEADSHA" FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 \
    "$S2B" mcp 2>"$TMP/s2b-$loss.err")"
  warn="$(grep -iE '^restact-bootstrap:.*unpinned' "$TMP/s2b-$loss.err" || true)"
  if [ "$out2b" = "cargo-fallback-restact-ran mcp" ] && [ -n "$warn" ] && grep -qF "$HEADSHA" <<<"$warn" && ! grep -qiE 'commit unknown' <<<"$warn" && grep -qE '[0-9]{4}-[0-9]{2}-[0-9]{2}' <<<"$warn"; then
    pass "unpinned HEAD with the stamp $loss: the warning still names the commit (from cargo's install metadata) and a build date"
  else
    fail "unpinned HEAD with the stamp $loss: expected the commit $HEADSHA in the warning, not 'unknown', got: $(cat "$TMP/s2b-$loss.err")"
  fi
done
# A pinned build is the reader's choice of release, not a surprise: no warning there.
S2C="$(scratch_bootstrap s2c-pinned-quiet)"
write_pins "$(dirname "$S2C")" "v1.2.3" "abababababababababababababababababababababababababababababababab" "$REV_PINNED"
CACHE2C="$(fresh_cache_home s2c-pinned-quiet)"
for launch in 1 2; do
  env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE2C" \
    CARGO_LOG="$TMP/s2c-cargo.log" CURL_SHOULD_FAIL=1 GH_SHOULD_FAIL=1 FAKE_HEAD_SHA="$HEADSHA" \
    FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 "$S2C" mcp >/dev/null 2>"$TMP/s2c-$launch.err"
  if grep -qi 'unpinned' "$TMP/s2c-$launch.err"; then
    fail "pinned source build launch $launch must not warn about unpinned HEAD, stderr: $(cat "$TMP/s2c-$launch.err")"
  else
    pass "pinned source build launch $launch prints no unpinned-HEAD warning"
  fi
done
if [ "$(grep -c '^cargo install' "$TMP/s2c-cargo.log")" -eq 1 ] && grep -q 'reusing previously' "$TMP/s2c-2.err"; then
  pass "pinned source build: launch 2 reused the cached build (and stayed quiet)"
else
  fail "pinned source build: expected one cargo install and a reuse on launch 2, got: $(cat "$TMP/s2c-cargo.log"); $(cat "$TMP/s2c-2.err")"
fi

# ============================================================================
# 3. sha256 mismatch on a downloaded release -> a hard failure: NEVER execs the
#    bad binary, and never builds from source instead (a mismatch means the
#    download or the pin is wrong, and a fallback would hide it).
# ============================================================================
S3="$(scratch_bootstrap s3-shamismatch)"
write_pins "$(dirname "$S3")" "v1.2.3" "0000000000000000000000000000000000000000000000000000000000000000" "1111111111111111111111111111111111111111"
CACHE3="$(fresh_cache_home s3-shamismatch)"
CARGO_LOG3="$TMP/s3-cargo.log"
CURL_LOG3="$TMP/s3-curl.log"

rc=0
out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE3" \
  CARGO_LOG="$CARGO_LOG3" CURL_LOG="$CURL_LOG3" \
  CURL_FIXTURE_CONTENT="totally-not-the-pinned-release" \
  FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 \
  "$S3" mcp 2>"$TMP/s3.err")" || rc=$?

if [ "$rc" -ne 0 ] && [ -z "$out" ]; then
  pass "sha256 mismatch exits nonzero and runs nothing"
else
  fail "sha256 mismatch: expected a nonzero exit and no output, got rc $rc, '$out' (stderr: $(cat "$TMP/s3.err"))"
fi
if [ ! -e "$CARGO_LOG3" ]; then
  pass "sha256 mismatch never falls back to cargo"
else
  fail "sha256 mismatch must not fall back to cargo, but cargo ran: $(cat "$CARGO_LOG3")"
fi
if grep -q "sha256 mismatch" "$TMP/s3.err" && grep -q "not retried as a source build" "$TMP/s3.err"; then
  pass "sha256 mismatch is diagnosed on stderr, and says it is not retried"
else
  fail "expected a 'sha256 mismatch' diagnostic on stderr, got: $(cat "$TMP/s3.err")"
fi
if [ -z "$(find "$CACHE3" -name 'restact-bootstrap.*' 2>/dev/null)" ]; then
  pass "sha256 mismatch removes its work dir"
else
  fail "sha256 mismatch left a work dir: $(find "$CACHE3" -name 'restact-bootstrap.*')"
fi
# The downloaded (bad) tarball must not be left executable/mistaken for the real thing.
downloaded_tarball="$CACHE3/v1.2.3/restact-v1.2.3-x86_64-unknown-linux-gnu.tar.gz"
if [ -e "$downloaded_tarball" ] && [ -x "$downloaded_tarball" ]; then
  fail "the failed-verification download was left executable: $downloaded_tarball"
else
  pass "the failed-verification download is not left as an executable artifact"
fi

# ============================================================================
# 3b. A failed download with a pinned rev -> cargo install --locked --rev <rev>
#     (never --tag: a tag can move), cached under cargo-install/<rev>.
# 3c. A pinned tag with no rev -> --locked --tag, cached under cargo-install/<tag>.
# 3d. A binary cached under another key (the old unkeyed cargo-install/bin, or
#     cargo-install/head) is never run once the pins name a rev.
# ============================================================================
REV="2222222222222222222222222222222222222222"
run_dl_fail() { # <name> <tag> <rev> -> stdout in $out, logs in $TMP/<name>-{cargo,curl}.log
  local s; s="$(scratch_bootstrap "$1")"
  write_pins "$(dirname "$s")" "$2" "abababababababababababababababababababababababababababababababab" "$3"
  out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$TMP/$1/cache" \
    CARGO_LOG="$TMP/$1-cargo.log" CURL_LOG="$TMP/$1-curl.log" CURL_SHOULD_FAIL=1 GH_SHOULD_FAIL=1 \
    FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 "$s" mcp 2>"$TMP/$1.err")"
}
run_dl_fail s3b-rev v1.2.3 "$REV"
if [ "$out" = "cargo-fallback-restact-ran mcp" ] \
  && grep -q -- " --locked " "$TMP/s3b-rev-cargo.log" && grep -q -- "--rev $REV " "$TMP/s3b-rev-cargo.log" \
  && ! grep -q -- '--tag' "$TMP/s3b-rev-cargo.log"; then
  pass "failed download with a pinned rev: cargo install --locked --rev <rev>, no --tag"
else
  fail "failed download with a pinned rev: expected --locked --rev $REV and no --tag, got '$out': $(cat "$TMP/s3b-rev-cargo.log" 2>/dev/null)"
fi
if grep -q -- "--root [^ ]*/cargo-install/$REV " "$TMP/s3b-rev-cargo.log" 2>/dev/null; then
  pass "failed download with a pinned rev: cached under cargo-install/<rev>"
else
  fail "failed download with a pinned rev: expected --root .../cargo-install/$REV, got: $(cat "$TMP/s3b-rev-cargo.log" 2>/dev/null)"
fi

run_dl_fail s3c-tag v1.2.3 ""
if [ "$out" = "cargo-fallback-restact-ran mcp" ] \
  && grep -q -- " --locked " "$TMP/s3c-tag-cargo.log" && grep -q -- "--tag v1.2.3 " "$TMP/s3c-tag-cargo.log" \
  && grep -q -- "--root [^ ]*/cargo-install/v1.2.3 " "$TMP/s3c-tag-cargo.log"; then
  pass "failed download with a tag and no rev: cargo install --locked --tag, cached under cargo-install/<tag>"
else
  fail "failed download with a tag and no rev: expected --locked --tag v1.2.3 under cargo-install/v1.2.3, got '$out': $(cat "$TMP/s3c-tag-cargo.log" 2>/dev/null)"
fi

S3D="$(scratch_bootstrap s3d-stale)"
write_pins "$(dirname "$S3D")" v1.2.3 "abababababababababababababababababababababababababababababababab" "$REV"
for stale in "$TMP/s3d-stale/cache/restact/restact/cargo-install" "$TMP/s3d-stale/cache/restact/restact/cargo-install/head"; do
  mkdir -p "$stale/bin"
  printf '#!/usr/bin/env bash\necho stale-binary-ran\n' >"$stale/bin/restact"; chmod +x "$stale/bin/restact"
done
out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$TMP/s3d-stale/cache" \
  CARGO_LOG="$TMP/s3d-cargo.log" CURL_SHOULD_FAIL=1 GH_SHOULD_FAIL=1 FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 "$S3D" mcp 2>"$TMP/s3d.err")"
if [ "$out" = "cargo-fallback-restact-ran mcp" ] && grep -q -- "--rev $REV " "$TMP/s3d-cargo.log" 2>/dev/null; then
  pass "a binary cached under another key is not run; the pinned rev is built"
else
  fail "stale cache: expected the pinned rev to be built, got '$out' (stderr: $(cat "$TMP/s3d.err"))"
fi
# A second launch reuses the rev's own build without running cargo again.
rm -f "$TMP/s3d-cargo.log"
out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$TMP/s3d-stale/cache" \
  CARGO_LOG="$TMP/s3d-cargo.log" CURL_SHOULD_FAIL=1 GH_SHOULD_FAIL=1 FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 "$S3D" mcp 2>"$TMP/s3d2.err")"
if [ "$out" = "cargo-fallback-restact-ran mcp" ] && [ ! -e "$TMP/s3d-cargo.log" ]; then
  pass "a second launch reuses the rev's cached build without running cargo"
else
  fail "rev cache reuse: expected the cached build and no cargo run, got '$out': $(cat "$TMP/s3d-cargo.log" 2>/dev/null)"
fi

# ============================================================================
# 4. Unsupported platform -> cargo fallback (no curl call: nothing to
#    download for a target the pins file doesn't cover at all).
# ============================================================================
S4="$(scratch_bootstrap s4-unsupported)"
write_pins "$(dirname "$S4")" "v1.2.3" "deadbeef"
CACHE4="$(fresh_cache_home s4-unsupported)"
CARGO_LOG4="$TMP/s4-cargo.log"
CURL_LOG4="$TMP/s4-curl.log"

out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE4" \
  CARGO_LOG="$CARGO_LOG4" CURL_LOG="$CURL_LOG4" \
  FAKE_UNAME_S=FreeBSD FAKE_UNAME_M=riscv64 \
  "$S4" mcp 2>"$TMP/s4.err")"

if [ "$out" = "cargo-fallback-restact-ran mcp" ]; then
  pass "unsupported platform (FreeBSD riscv64) falls back to cargo"
else
  fail "unsupported-platform fallback: expected 'cargo-fallback-restact-ran mcp', got '$out' (stderr: $(cat "$TMP/s4.err"))"
fi
if [ -f "$CURL_LOG4" ]; then
  fail "unsupported-platform fallback: curl should never be invoked, but it was: $(cat "$CURL_LOG4")"
else
  pass "unsupported-platform fallback: curl was never invoked"
fi

# ============================================================================
# 4b. Intel macOS (Darwin x86_64) has no prebuilt -> cargo fallback, never a
#     download, even if a stale pins file carries a sha for that triple.
# ============================================================================
S4B="$(scratch_bootstrap s4b-intel-mac)"
write_pins "$(dirname "$S4B")" "v1.2.3" "deadbeef"
printf 'SHA256_X86_64_APPLE_DARWIN="deadbeef"\n' >>"$(dirname "$S4B")/restact-pins.env"
CACHE4B="$(fresh_cache_home s4b-intel-mac)"
CARGO_LOG4B="$TMP/s4b-cargo.log"
CURL_LOG4B="$TMP/s4b-curl.log"

out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE4B" \
  CARGO_LOG="$CARGO_LOG4B" CURL_LOG="$CURL_LOG4B" \
  FAKE_UNAME_S=Darwin FAKE_UNAME_M=x86_64 \
  "$S4B" mcp 2>"$TMP/s4b.err")"

if [ "$out" = "cargo-fallback-restact-ran mcp" ]; then
  pass "Darwin x86_64 falls back to cargo (stdout is only the exec'd binary's)"
else
  fail "Darwin x86_64 fallback: expected 'cargo-fallback-restact-ran mcp', got '$out' (stderr: $(cat "$TMP/s4b.err"))"
fi
if [ -f "$CURL_LOG4B" ]; then
  fail "Darwin x86_64 fallback: curl should never be invoked, but it was: $(cat "$CURL_LOG4B")"
else
  pass "Darwin x86_64 fallback: curl was never invoked"
fi
# The reason must be the platform, not a failed download attempt: a failed public download with
# no gh or token also lands in cargo, so only the logged reason tells the two apart.
if grep -q 'unsupported platform (Darwin x86_64)' "$TMP/s4b.err"; then
  pass "Darwin x86_64 fallback: reason is the unsupported platform"
else
  fail "Darwin x86_64 fallback: expected the 'unsupported platform' reason, stderr: $(cat "$TMP/s4b.err")"
fi

# ============================================================================
# 4c. Darwin x86_64 under Rosetta (sysctl.proc_translated = 1) is really Apple
#     silicon: it takes the aarch64-apple-darwin prebuilt. Any other answer
#     (0, missing key, failing or absent sysctl) stays x86_64 -> cargo fallback.
# ============================================================================
run_darwin_x86() { # <name> [env VAR=VAL ...]; leaves stderr in $TMP/<name>.err, logs in $TMP/<name>-{gh,cargo}.log
  local name="$1"; shift
  local s; s="$(scratch_bootstrap "$name")"
  write_pins "$(dirname "$s")" "v1.2.3" "deadbeef"
  env -i PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$(fresh_cache_home "$name")" \
    GH_LOG="$TMP/$name-gh.log" CARGO_LOG="$TMP/$name-cargo.log" \
    FAKE_UNAME_S=Darwin FAKE_UNAME_M=x86_64 "$@" \
    "$s" mcp >/dev/null 2>"$TMP/$name.err"
}

run_darwin_x86 s4c-rosetta FAKE_SYSCTL_OUT=1 || true
if grep -q 'unsupported platform' "$TMP/s4c-rosetta.err" \
  || ! grep -q 'restact-v1.2.3-aarch64-apple-darwin.tar.gz' "$TMP/s4c-rosetta-gh.log" 2>/dev/null; then
  fail "Rosetta (proc_translated=1): expected the aarch64-apple-darwin download, gh log: $(cat "$TMP/s4c-rosetta-gh.log" 2>/dev/null), stderr: $(cat "$TMP/s4c-rosetta.err")"
else
  pass "Darwin x86_64 under Rosetta selects aarch64-apple-darwin"
fi

for cell in "s4c-zero:FAKE_SYSCTL_OUT=0" "s4c-missing:FAKE_SYSCTL_RC=1" "s4c-broken:FAKE_SYSCTL_OUT=garbage FAKE_SYSCTL_RC=2"; do
  name="${cell%%:*}"
  # shellcheck disable=SC2086
  run_darwin_x86 "$name" ${cell#*:} || true
  if grep -q 'unsupported platform (Darwin x86_64)' "$TMP/$name.err" && [ ! -e "$TMP/$name-gh.log" ]; then
    pass "Darwin x86_64, native ($name): stays x86_64, cargo fallback"
  else
    fail "Darwin x86_64 native ($name): expected the unsupported-platform fallback, stderr: $(cat "$TMP/$name.err")"
  fi
done

# No sysctl on PATH at all (not even the host's): same answer. Symlink only the
# tools the script needs into a private bin dir.
NOSYSCTL_BIN="$TMP/nosysctl-bin"
mkdir -p "$NOSYSCTL_BIN"
cp "$STUBBIN/uname" "$STUBBIN/curl" "$STUBBIN/cargo" "$STUBBIN/gh" "$NOSYSCTL_BIN/"
for t in bash env awk tr head mkdir rm cat dirname sha256sum tar chmod mktemp mv; do
  p="$(command -v "$t" 2>/dev/null)" && ln -sf "$p" "$NOSYSCTL_BIN/$t"
done
S4D="$(scratch_bootstrap s4d-nosysctl)"
write_pins "$(dirname "$S4D")" "v1.2.3" "deadbeef"
env -i PATH="$NOSYSCTL_BIN" HOME="$TMP" XDG_CACHE_HOME="$(fresh_cache_home s4d-nosysctl)" \
  CARGO_LOG="$TMP/s4d-cargo.log" FAKE_UNAME_S=Darwin FAKE_UNAME_M=x86_64 \
  "$S4D" mcp >/dev/null 2>"$TMP/s4d.err" || true
if grep -q 'unsupported platform (Darwin x86_64)' "$TMP/s4d.err"; then
  pass "Darwin x86_64 with no sysctl on PATH: stays x86_64, cargo fallback"
else
  fail "Darwin x86_64, sysctl absent: expected the unsupported-platform fallback, stderr: $(cat "$TMP/s4d.err")"
fi

# ============================================================================
# 5. Cache hit (a previously-verified extract already sits in the cache) ->
#    execs straight from cache, skipping curl AND cargo entirely.
# ============================================================================
S5="$(scratch_bootstrap s5-cachehit)"
write_pins "$(dirname "$S5")" "v1.2.3" "irrelevant-when-cached"
CACHE5="$(fresh_cache_home s5-cachehit)"
CARGO_LOG5="$TMP/s5-cargo.log"
CURL_LOG5="$TMP/s5-curl.log"
CACHED_DIR="$CACHE5/restact/restact/v1.2.3/restact-v1.2.3-x86_64-unknown-linux-gnu"
mkdir -p "$CACHED_DIR/bin"
cat >"$CACHED_DIR/bin/restact" <<'BIN'
#!/usr/bin/env bash
echo "cache-hit-ran $*"
BIN
chmod +x "$CACHED_DIR/bin/restact"

out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE5" \
  CARGO_LOG="$CARGO_LOG5" CURL_LOG="$CURL_LOG5" \
  FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 \
  "$S5" mcp 2>"$TMP/s5.err")"

if [ "$out" = "cache-hit-ran mcp" ]; then
  pass "a cached, previously-verified extract execs directly (no re-download, no re-verify)"
else
  fail "cache-hit: expected 'cache-hit-ran mcp', got '$out' (stderr: $(cat "$TMP/s5.err"))"
fi
if [ -f "$CURL_LOG5" ] || [ -f "$CARGO_LOG5" ]; then
  fail "cache-hit should skip both curl and cargo entirely; curl log: $(cat "$CURL_LOG5" 2>/dev/null), cargo log: $(cat "$CARGO_LOG5" 2>/dev/null)"
else
  pass "cache-hit invokes neither curl nor cargo"
fi

# ============================================================================
# 6. No cargo on PATH at all, with a fallback triggered -> exits nonzero with
#    a clear stderr message (never hangs, never crashes obscurely).
# ============================================================================
NOCARGO_BIN="$TMP/nocargo-bin"
mkdir -p "$NOCARGO_BIN"
cp "$STUBBIN/uname" "$STUBBIN/curl" "$NOCARGO_BIN/"
S6="$(scratch_bootstrap s6-nocargo)"
write_pins "$(dirname "$S6")" ""
CACHE6="$(fresh_cache_home s6-nocargo)"

if env -i TMPDIR="$TMP" PATH="$NOCARGO_BIN:/usr/bin:/bin" HOME="$TMP" XDG_CACHE_HOME="$CACHE6" \
  FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 \
  "$S6" mcp >/dev/null 2>"$TMP/s6.err"; then
  fail "no cargo on PATH should exit nonzero, not succeed"
else
  if grep -q "cargo not found" "$TMP/s6.err"; then
    pass "no cargo on PATH: clear stderr diagnostic + nonzero exit"
  else
    fail "expected a 'cargo not found' diagnostic, got: $(cat "$TMP/s6.err")"
  fi
  if grep -q 'RESTACT_MCP_BOOTSTRAP_BIN' "$TMP/s6.err" && ! grep -q 'wait for a released binary' "$TMP/s6.err"; then
    pass "no cargo on PATH: the message names RESTACT_MCP_BOOTSTRAP_BIN, no 'wait for a released binary'"
  else
    fail "no-cargo message should point at RESTACT_MCP_BOOTSTRAP_BIN and not say to wait for a release, got: $(cat "$TMP/s6.err")"
  fi
fi

# ============================================================================
# 7. Downloaded tarball passes sha256 verification but isn't valid gzip (e.g.
#    a truncated download or a CDN hiccup that still lands on the pinned
#    byte-for-byte content) -> `tar -xzf` fails; NEVER execs a
#    partially-unpacked binary, diagnoses the failure on stderr, cleans up
#    the bad tarball, and falls back to cargo (M6 hardening: this used to
#    abort under `set -e` with no diagnostic and no fallback).
# ============================================================================
S7="$(scratch_bootstrap s7-badtar)"
CORRUPT_CONTENT="not-a-real-gzip-tarball-just-plain-text"
if command -v sha256sum >/dev/null 2>&1; then
  CORRUPT_SHA="$(printf '%s' "$CORRUPT_CONTENT" | sha256sum | awk '{print $1}')"
else
  CORRUPT_SHA="$(printf '%s' "$CORRUPT_CONTENT" | shasum -a 256 | awk '{print $1}')"
fi
write_pins "$(dirname "$S7")" "v1.2.3" "$CORRUPT_SHA"
CACHE7="$(fresh_cache_home s7-badtar)"
CARGO_LOG7="$TMP/s7-cargo.log"
CURL_LOG7="$TMP/s7-curl.log"

out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE7" \
  CARGO_LOG="$CARGO_LOG7" CURL_LOG="$CURL_LOG7" \
  CURL_FIXTURE_CONTENT="$CORRUPT_CONTENT" \
  FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 \
  "$S7" mcp 2>"$TMP/s7.err")"

if [ "$out" = "cargo-fallback-restact-ran mcp" ]; then
  pass "a sha256-verified but non-gzip (corrupt) download falls back to cargo, not a silent abort"
else
  fail "corrupt-tarball fallback: expected 'cargo-fallback-restact-ran mcp', got '$out' (stderr: $(cat "$TMP/s7.err"))"
fi
if grep -q "sha256 verified" "$TMP/s7.err"; then
  pass "corrupt-tarball fallback: sha256 verification itself passed (proving extraction, not verification, is what failed)"
else
  fail "expected the sha256-verified log line before the extraction attempt, got: $(cat "$TMP/s7.err")"
fi
if grep -q "extraction of .* failed" "$TMP/s7.err"; then
  pass "tar extraction failure is diagnosed on stderr"
else
  fail "expected an extraction-failure diagnostic on stderr, got: $(cat "$TMP/s7.err")"
fi
downloaded_tarball7="$CACHE7/restact/restact/v1.2.3/restact-v1.2.3-x86_64-unknown-linux-gnu.tar.gz"
if [ -e "$downloaded_tarball7" ]; then
  fail "the failed-extraction tarball was left behind: $downloaded_tarball7"
else
  pass "the failed-extraction tarball is cleaned up"
fi
if [ -f "$CARGO_LOG7" ] && grep -q -- '--tag v1.2.3' "$CARGO_LOG7"; then
  pass "corrupt-tarball fallback pins cargo install to the release tag (v1.2.3)"
else
  fail "expected cargo install --tag v1.2.3, got: $(cat "$CARGO_LOG7" 2>/dev/null)"
fi

# ============================================================================
# 8. Token fallback. gh fails + GITHUB_TOKEN -> GitHub API with a Bearer
#    header (token never logged); gh fails + no token -> cargo fallback with a
#    clear stderr line, no API call (only the unauthenticated public attempt); the cargo fallback always sets
#    CARGO_NET_GIT_FETCH_WITH_CLI=true.
# ============================================================================
S8="$(scratch_bootstrap s8-auth)"
FIX8="fixture-tarball-bytes"
write_pins "$(dirname "$S8")" "v1.2.3" "$(printf '%s' "$FIX8" | sha256sum | awk '{print $1}')"
CACHE8="$(fresh_cache_home s8-auth)"
CURL_LOG8="$TMP/s8-curl.log"
out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE8" \
  GH_SHOULD_FAIL=1 GITHUB_TOKEN="s3cret-token-value" CURL_LOG="$CURL_LOG8" \
  CURL_ASSET_NAME="restact-v1.2.3-x86_64-unknown-linux-gnu.tar.gz" CURL_FIXTURE_CONTENT="$FIX8" \
  FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 "$S8" mcp 2>"$TMP/s8.err")" || true
if grep -q 'sha256 verified' "$TMP/s8.err" && grep -q 'Authorization: Bearer s3cret-token-value' "$CURL_LOG8" \
  && grep -q 'releases/assets/4242' "$CURL_LOG8"; then
  pass "gh failure + GITHUB_TOKEN: asset fetched via the API asset endpoint with a Bearer header"
else
  fail "expected API download with Bearer token; stderr: $(cat "$TMP/s8.err"); curl log: $(cat "$CURL_LOG8" 2>/dev/null)"
fi
if grep 'releases/download/' "$CURL_LOG8" | grep -q 'Authorization'; then
  fail "the public release download carried an Authorization header: $(cat "$CURL_LOG8")"
else
  pass "the public release download line carries no Authorization header even with GITHUB_TOKEN set"
fi
if grep -q 's3cret-token-value' "$TMP/s8.err"; then
  fail "the token leaked to stderr"
else
  pass "the token is never echoed"
fi

S9="$(scratch_bootstrap s9-notoken)"
write_pins "$(dirname "$S9")" "v1.2.3" "0000000000000000000000000000000000000000000000000000000000000000"
CACHE9="$(fresh_cache_home s9-notoken)"
CURL_LOG9="$TMP/s9-curl.log"
CARGO_LOG9="$TMP/s9-cargo.log"
out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE9" \
  GH_SHOULD_FAIL=1 CURL_LOG="$CURL_LOG9" CARGO_LOG="$CARGO_LOG9" \
  FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 "$S9" mcp 2>"$TMP/s9.err")" || true
if [ "$out" = "cargo-fallback-restact-ran mcp" ] && grep -q 'GITHUB_TOKEN' "$TMP/s9.err" && ! grep -q 'api.github.com' "$CURL_LOG9"; then
  pass "no gh success and no token: clear stderr line, straight to cargo after the public attempt, no API call"
else
  fail "no-credential path wrong; out='$out' stderr: $(cat "$TMP/s9.err")"
fi
if grep -q 'CARGO_NET_GIT_FETCH_WITH_CLI=true' "$CARGO_LOG9"; then
  pass "cargo fallback sets CARGO_NET_GIT_FETCH_WITH_CLI=true"
else
  fail "cargo fallback must set CARGO_NET_GIT_FETCH_WITH_CLI=true: $(cat "$CARGO_LOG9" 2>/dev/null)"
fi

# ============================================================================
# 10. The release tarball layout (restact#485 T12): restact-<tag>-<target>/bin/restact, next to
#     share/ and the licences. The bootstrap execs bin/restact; a tarball in the old flat layout
#     (restact-<tag>-<target>/restact) is NOT exec'd: it is diagnosed and falls back to cargo.
# ============================================================================
mk_tarball() { # mk_tarball OUT LAYOUT(bin|flat) : a real .tar.gz whose binary prints "tarball-<layout>-ran ARGS"
  local out="$1" layout="$2" d
  d="$TMP/mk-$layout/restact-v1.2.3-x86_64-unknown-linux-gnu"
  rm -rf "$TMP/mk-$layout"; mkdir -p "$d"
  if [ "$layout" = bin ]; then
    mkdir -p "$d/bin" "$d/share/restact"
    # Each tarball binary drops a marker when it runs, so "the flat binary never ran" is observable.
    printf '#!/usr/bin/env bash\n: > "%s"\necho "tarball-bin-ran $*"\n' "$TMP/s10-bin-ran" >"$d/bin/restact"; chmod +x "$d/bin/restact"
    printf 'MIT\n' >"$d/LICENSE-MIT"
  else
    printf '#!/usr/bin/env bash\n: > "%s"\necho "tarball-flat-ran $*"\n' "$TMP/s10-flat-ran" >"$d/restact"; chmod +x "$d/restact"
  fi
  tar -C "$TMP/mk-$layout" -czf "$out" restact-v1.2.3-x86_64-unknown-linux-gnu
}
sha_of() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'; else shasum -a 256 "$1" | awk '{print $1}'; fi; }

for LAYOUT in bin flat; do
  S10="$(scratch_bootstrap s10-$LAYOUT)"
  TB10="$TMP/s10-$LAYOUT.tar.gz"; mk_tarball "$TB10" "$LAYOUT"
  write_pins "$(dirname "$S10")" "v1.2.3" "$(sha_of "$TB10")"
  CACHE10="$(fresh_cache_home s10-$LAYOUT)"
  out="$(env -i PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE10" \
    GH_LOG="$TMP/s10-$LAYOUT-gh.log" CURL_FIXTURE_FILE="$TB10" CARGO_LOG="$TMP/s10-$LAYOUT-cargo.log" \
    FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 "$S10" mcp 2>"$TMP/s10-$LAYOUT.err")" || true
  if [ "$LAYOUT" = bin ]; then
    if [ "$out" = "tarball-bin-ran mcp" ]; then
      pass "a verified tarball in the bin/ layout is extracted and bin/restact is exec'd"
    else
      fail "bin/ layout: expected 'tarball-bin-ran mcp', got '$out' (stderr: $(cat "$TMP/s10-bin.err"))"
    fi
    # The marker mechanism works: the bin/ binary really ran and left its marker (so the absence of the
    # flat marker below is evidence, not a vacuous pass).
    if [ -e "$TMP/s10-bin-ran" ]; then pass "the bin/ binary ran and left its marker (the marker mechanism is live)"
    else fail "bin/ layout: the binary left no s10-bin-ran marker, so the flat marker check below proves nothing"; fi
    if [ -x "$CACHE10/restact/restact/v1.2.3/restact-v1.2.3-x86_64-unknown-linux-gnu/bin/restact" ]; then
      pass "the verified extract is cached at <tag>/restact-<tag>-<target>/bin/restact"
    else
      fail "bin/ layout: nothing cached at .../restact-v1.2.3-x86_64-unknown-linux-gnu/bin/restact"
    fi
  else
    if [ "$out" = "cargo-fallback-restact-ran mcp" ] && [ ! -e "$TMP/s10-flat-ran" ]; then
      pass "a tarball in the old flat layout is not exec'd: the bootstrap falls back to cargo"
    else
      fail "flat layout must fall back to cargo, got '$out' (stderr: $(cat "$TMP/s10-flat.err"))"
    fi
    if [ -s "$TMP/s10-flat-cargo.log" ] && ! printf '%s' "$out" | grep -q tarball-flat-ran; then
      pass "flat layout: cargo was invoked and the flat binary never ran"
    else
      fail "flat layout: expected the cargo fallback to have run"
    fi
  fi
done

# ============================================================================
# 11. A public success with a token set: the token is never sent to the public
#     URL (here a mirror base), gh is never consulted, the sha is verified.
# ============================================================================
S11="$(scratch_bootstrap s11-mirror)"
FIX11="fixture-tarball-bytes-11"
write_pins "$(dirname "$S11")" "v1.2.3" "$(printf '%s' "$FIX11" | sha256sum | awk '{print $1}')"
CACHE11="$(fresh_cache_home s11-mirror)"
CURL_LOG11="$TMP/s11-curl.log"; GH_LOG11="$TMP/s11-gh.log"
env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE11" \
  GITHUB_TOKEN="s3cret-token-value" RESTACT_MCP_RELEASE_BASE_URL="https://mirror.example/dl" \
  CURL_PUBLIC_OK=1 CURL_LOG="$CURL_LOG11" GH_LOG="$GH_LOG11" CURL_FIXTURE_CONTENT="$FIX11" \
  FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 "$S11" mcp >/dev/null 2>"$TMP/s11.err" || true
if grep -q 'https://mirror.example/dl/v1.2.3/restact-v1.2.3-x86_64-unknown-linux-gnu.tar.gz' "$CURL_LOG11"; then
  pass "RESTACT_MCP_RELEASE_BASE_URL: the mirror URL <base>/<tag>/<asset> is fetched"
else
  fail "mirror URL not fetched; curl log: $(cat "$CURL_LOG11" 2>/dev/null)"
fi
if grep 'mirror.example' "$CURL_LOG11" | grep -q 'Authorization'; then
  fail "the token was sent to the public mirror URL: $(cat "$CURL_LOG11")"
else
  pass "the public download carries no Authorization header although GITHUB_TOKEN is set"
fi
if [ ! -s "$GH_LOG11" ]; then pass "a public success never consults gh"; else fail "gh was invoked after a public success: $(cat "$GH_LOG11")"; fi
if grep -q 'sha256 verified' "$TMP/s11.err"; then pass "the mirror download is sha256-verified"; else fail "no sha verification: $(cat "$TMP/s11.err")"; fi

# ============================================================================
# 12. Cache integrity (verify -> extract -> atomic rename). A planted
#     unverified tarball, a partial extract with no binary and a stale staging
#     dir in the cache are all ignored or replaced: the verified tarball's
#     binary runs, the partial dir is gone, and no work dir of ours is left.
# ============================================================================
S12="$(scratch_bootstrap s12-stale)"
TB12="$TMP/s12.tar.gz"; mk_tarball "$TB12" bin
write_pins "$(dirname "$S12")" "v1.2.3" "$(sha_of "$TB12")"
CACHE12="$(fresh_cache_home s12-stale)"
TD12="$CACHE12/restact/restact/v1.2.3"
mkdir -p "$TD12/restact-v1.2.3-x86_64-unknown-linux-gnu/junk" "$TD12/restact-bootstrap.ABCDEF/stage" "$TD12/restact-bootstrap.OLDOLD/stage"
touch -t 202001010000 "$TD12/restact-bootstrap.OLDOLD"   # far older than the one-hour sweep age
: > "$TD12/restact-v1.2.3-x86_64-unknown-linux-gnu/junk/partial"
printf 'planted-unverified' >"$TD12/restact-v1.2.3-x86_64-unknown-linux-gnu.tar.gz"
out="$(env -i TMPDIR="$TMP" PATH="$STUB_PATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE12" \
  CURL_FIXTURE_FILE="$TB12" GH_LOG="$TMP/s12-gh.log" CARGO_LOG="$TMP/s12-cargo.log" \
  FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 "$S12" mcp 2>"$TMP/s12.err")" || true
if [ "$out" = "tarball-bin-ran mcp" ]; then
  pass "a planted tarball and a partial extract in the cache do not stop the verified binary running"
else
  fail "stale cache: expected 'tarball-bin-ran mcp', got '$out' (stderr: $(cat "$TMP/s12.err"))"
fi
if [ ! -e "$TD12/restact-v1.2.3-x86_64-unknown-linux-gnu/junk" ] && [ -x "$TD12/restact-v1.2.3-x86_64-unknown-linux-gnu/bin/restact" ]; then
  pass "the partial extract was replaced by the verified tree"
else
  fail "partial extract not replaced: $(find "$TD12" -maxdepth 3 | tr '\n' ' ')"
fi
if [ "$(find "$TD12" -maxdepth 1 -name 'restact-bootstrap.??????' | wc -l)" -eq 1 ] && [ -d "$TD12/restact-bootstrap.ABCDEF" ]; then
  pass "no work dir of this run is left; the fresh pre-seeded one is untouched"
else
  fail "work dirs left: $(find "$TD12" -maxdepth 1 -name 'restact-bootstrap.*' | tr '\n' ' ')"
fi

if [ ! -e "$TD12/restact-bootstrap.OLDOLD" ]; then
  pass "the sweep removed a work dir older than an hour"
else
  fail "the old work dir was not swept"
fi

# ============================================================================
# 13. Placement race, made deterministic. Each mode plants a tree at the cache
#     slot as a concurrent launch would, and pins one rule:
#       valid  - planted during extraction (before our check): the planted
#                binary is used and ours is dropped.
#       broken - a planted partial tree: it is moved aside and ours replaces it
#                (the retry path).
#       late   - a valid tree appears after our "is a binary there?" check, at
#                the placement step itself (mv/rm wrappers plant it once, with
#                a winner-marker file): it is never deleted.
#     Every mode: exit 0, the expected binary ran, no work dir left.
# ============================================================================
RACEBIN="$TMP/racebin"; mkdir -p "$RACEBIN"
cat >"$RACEBIN/tar" <<'STUB'
#!/usr/bin/env bash
/usr/bin/tar "$@" || exit $?
slot="$XDG_CACHE_HOME/restact/restact/v1.2.3/restact-v1.2.3-x86_64-unknown-linux-gnu"
case "${PLANT:-}" in
  valid) mkdir -p "$slot/bin"; printf '#!/usr/bin/env bash\necho "planted-ran $*"\n' >"$slot/bin/restact"; chmod +x "$slot/bin/restact" ;;
  broken) mkdir -p "$slot/junk"; : >"$slot/junk/partial" ;;
esac
STUB
chmod +x "$RACEBIN/tar"
# late mode: mv and rm wrappers (real tools resolved on the script's own PATH, since a guard
# script on the caller's PATH would find the wrapper again and loop)
# plant the winner's tree once, on the first call naming the slot or "<tagdir>/".
RACELATE="$TMP/racelate"; mkdir -p "$RACELATE"
REAL_MV="$(PATH="$STUB_PATH"; command -v mv)"; REAL_RM="$(PATH="$STUB_PATH"; command -v rm)"
for w in mv rm; do
  real="$REAL_MV"; [ "$w" = rm ] && real="$REAL_RM"
  cat >"$RACELATE/$w" <<STUB
#!/usr/bin/env bash
if [ ! -e "\$PLANT_ONCE" ]; then
  hit=0
  for a in "\$@"; do if [ "\$a" = "\$SLOT13" ] || [ "\$a" = "\$TAGDIR13/" ]; then hit=1; fi; done
  if [ "\$hit" = 1 ]; then
    : >"\$PLANT_ONCE"
    mkdir -p "\$SLOT13/bin"; printf '#!/usr/bin/env bash\\necho "planted-ran \$*"\\n' >"\$SLOT13/bin/restact"
    chmod +x "\$SLOT13/bin/restact"; : >"\$SLOT13/winner-marker"
  fi
fi
exec $real "\$@"
STUB
  chmod +x "$RACELATE/$w"
done
for PLANT in valid broken late; do
  S13="$(scratch_bootstrap s13-$PLANT)"
  TB13="$TMP/s13-$PLANT.tar.gz"; mk_tarball "$TB13" bin
  write_pins "$(dirname "$S13")" "v1.2.3" "$(sha_of "$TB13")"
  CACHE13="$(fresh_cache_home s13-$PLANT)"
  rc=0
  TAGDIR13="$CACHE13/restact/restact/v1.2.3"; SLOT13="$TAGDIR13/restact-v1.2.3-x86_64-unknown-linux-gnu"
  RPATH="$RACEBIN:$STUB_PATH"; [ "$PLANT" = late ] && RPATH="$RACELATE:$STUB_PATH"
  out="$(env -i TMPDIR="$TMP" PATH="$RPATH" HOME="$TMP" XDG_CACHE_HOME="$CACHE13" PLANT="$PLANT" \
    SLOT13="$SLOT13" TAGDIR13="$TAGDIR13" PLANT_ONCE="$TMP/s13-$PLANT.once" CURL_FIXTURE_FILE="$TB13" FAKE_UNAME_S=Linux FAKE_UNAME_M=x86_64 "$S13" mcp 2>"$TMP/s13-$PLANT.err")" || rc=$?
  want="planted-ran mcp"; [ "$PLANT" = broken ] && want="tarball-bin-ran mcp"
  if [ "$rc" -eq 0 ] && [ "$out" = "$want" ]; then
    pass "placement race ($PLANT tree planted): exit 0 and the expected binary ran"
  else
    fail "placement race ($PLANT): rc=$rc out='$out' (wanted '$want'); stderr: $(cat "$TMP/s13-$PLANT.err")"
  fi
  if [ "$PLANT" = late ]; then
    if [ -e "$SLOT13/winner-marker" ]; then pass "placement race (late): the winner's tree was not deleted"
    else fail "placement race (late): the winner's tree (marker) was deleted"; fi
  fi
  if [ -z "$(find "$CACHE13" -name 'restact-bootstrap.??????' 2>/dev/null)" ]; then
    pass "placement race ($PLANT): no work dir left behind"
  else
    fail "placement race ($PLANT): leftovers: $(find "$CACHE13" -name 'restact-bootstrap.*' | tr '\n' ' ')"
  fi
done

# ============================================================================
# The install commands the plugin docs hand to a reader follow the pins file:
# --locked always, exactly `--tag <RESTACT_MCP_RELEASE_TAG>` once a release is
# pinned, and no --tag/--rev before (there is no tag to name yet).
# ============================================================================
CONS="$TMP/consistency"
UPDATER="$REPO_ROOT/plugins/tools/update-restact-pins.sh"
# shellcheck source=lib-install-lines.sh
# shellcheck source-path=SCRIPTDIR
. "$REPO_ROOT/plugins/tools/lib-install-lines.sh"   # the production reader, run on every case below
RA="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
RB="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
U="https://github.com/restact/restactd"
# shellcheck disable=SC2016 # the literal text of a shell expansion, as the docs write it
XR='"${XDG_CACHE_HOME:-$HOME/.cache}"/restact/restact/cargo-install'
mkdir -p "$CONS"
# The pins file the updater itself renders for rev RA, so --check judges only the docs.
PINS_RA="$CONS/pins-RA.env"
"$UPDATER" v9.9.9-fixture --rev "$RA" --checksums-file "$REPO_ROOT/plugins/tools/testdata/checksums-fixture.txt" --pins-file "$PINS_RA" >/dev/null

# verdict <name> <pins-rev> — runs the oracle, the production reader and (pinned) the
# production --check on $CONS/<name>/plugins; prints "pass" or "fail" for each, space separated.
verdicts() {
  local d="$CONS/$1/plugins" pins o pr cl="-"
  if [ -n "$2" ]; then pins="$PINS_RA"; else pins="$CONS/$1/restact-pins.env"; write_pins "$CONS/$1" ""; fi
  [ -z "$(ti_problems "$d" "$pins")" ] && o=pass || o=fail
  [ -z "$(install_line_problems "$d" "$pins")" ] && pr=pass || pr=fail
  if [ -n "$2" ]; then
    if "$UPDATER" v9.9.9-fixture --check --rev "$2" --checksums-file "$REPO_ROOT/plugins/tools/testdata/checksums-fixture.txt" \
      --pins-file "$pins" --docs-dir "$d" >/dev/null 2>&1; then cl=pass; else cl=fail; fi
  fi
  echo "$o $pr $cl"
}
check_case() { # <name> <pins-rev> <expect: pass|fail> <label>
  local v o pr cl; v="$(verdicts "$1" "$2")"; read -r o pr cl <<<"$v"
  if [ "$o" = "$3" ] && [ "$pr" = "$3" ] && { [ "$cl" = - ] || [ "$cl" = "$3" ]; }; then
    pass "install-line consistency ($4): $3 by the oracle, the production reader and --check"
  else
    fail "install-line consistency ($4): expected $3; oracle=$o production-reader=$pr production-check=$cl"
  fi
}
mk_docs() { # <name> <rev-in-docs or ""> [root-key] -> a doc tree under $CONS/<name>/plugins
  local d="$CONS/$1/plugins" r="" key="${3:-${2:-head}}"
  [ -z "$2" ] || r=" --rev $2"
  mkdir -p "$d/a/skills/x"
  {
    echo "Install it with \`cargo install --locked$r --git $U restact\`."
    echo "> Or with \`cargo install --locked$r --git $U restactd\`, the same release."
    echo "Source: $U for the code."
  } >"$d/a/skills/x/SKILL.md"
  printf '%s\n' '```sh' "cargo install --locked$r --git $U --root $XR/$key restact" '```' >"$d/README.md"
}
doc_case() { # <name> <pins-rev> <docs-rev> <expect> [root-key]
  mk_docs "$1" "$3" "${5:-}"
  check_case "$1" "$2" "$4" "pins rev '${2:-<empty>}', docs '${3:-<unpinned>}'${5:+, root $5}"
}
doc_case c-match "$RA" "$RA" pass
doc_case c-empty-both "" "" pass
doc_case c-pinned-unpinned-lines "$RA" "" fail
doc_case c-wrong-rev "$RA" "$RB" fail
doc_case c-empty-pins-pinned-line "" "$RA" fail
doc_case c-pinned-root-head "$RA" "$RA" fail head
doc_case c-empty-root-rev "" "" fail "$RA"

# line_case <name> <pins-rev> <expect> <command text>: one good command (matching the pins) beside the one under test.
line_case() {
  local d="$CONS/$1/plugins" good="cargo install --locked --git $U restact"
  [ -z "$2" ] || good="cargo install --locked --rev $2 --git $U restact"
  mkdir -p "$d"
  # shellcheck disable=SC2016 # the backticks are Markdown, not a command substitution
  printf 'Good: `%s`.\n\nUnder test: `%s`.\n' "$good" "$4" >"$d/README.md"
  check_case "$1" "$2" "$3" "$4"
}
# Each rule of the checker has a case that only it can fail.
line_case r-base "$RA" pass "cargo install --locked --rev $RA --git $U restact"
line_case r-no-locked "$RA" fail "cargo install --rev $RA --git $U restact"
line_case r-no-locked-unpinned "" fail "cargo install --git $U restact"
line_case r-tag-beside-rev "$RA" fail "cargo install --locked --rev $RA --tag v1.2.3 --git $U restact"
line_case r-tag-unpinned "" fail "cargo install --locked --tag v1.2.3 --git $U restact"
line_case r-tag-only "$RA" fail "cargo install --locked --tag v1.2.3 --git $U restact"
line_case r-two-revs "$RA" fail "cargo install --locked --rev $RA --rev $RA --git $U restact"
line_case r-rev-after-git "$RA" fail "cargo install --locked --git $U --rev $RA restact"
line_case r-rev-empty-pins "" fail "cargo install --locked --rev $RA --git $U restact"
line_case r-root-other "$RA" fail "cargo install --locked --rev $RA --git $U --root $XR/zzz restact"
line_case r-root-head-pinned "$RA" fail "cargo install --locked --rev $RA --git $U --root $XR/head restact"
line_case r-root-rev-empty "" fail "cargo install --locked --git $U --root $XR/$RA restact"
line_case r-root-ok "$RA" pass "cargo install --locked --rev $RA --git $U --root $XR/$RA restact"
# An odd spelling of our install command is refused, never skipped: a reader that does not
# recognise it would leave an unpinned command green.
n=0
while IFS= read -r odd; do
  n=$((n + 1))
  for pr in "" "$RA"; do
    line_case "odd-$n-${pr:+pinned}${pr:-unpinned}" "$pr" fail "$odd"
  done
done <<EOF2
cargo install --locked --git $U.git restact
cargo install --locked --git $U/ restact
cargo install --locked --git=$U restact
cargo install --locked --git "$U" restact
cargo install --locked --git HTTPS://GITHUB.COM/Restact/restactd restact
cargo install --locked --git https://www.github.com/restact/restactd restact
cargo install --locked --git http://github.com/restact/restactd restact
cargo install --locked --git ssh://git@github.com/restact/restactd restact
cargo install --locked --git git@github.com:restact/restactd.git restact
cargo +stable install --locked --git $U restact
cargo install restact --locked --git $U
cargo binstall --git $U restact
EOF2
# After the URL only --root <path>, --force and the crate name may follow: cargo lets a
# trailing --branch/--tag override --rev, so any other flag there installs a moving ref.
RC="cccccccccccccccccccccccccccccccccccccccc"
for pr in "" "$RA"; do
  lab="${pr:+pinned}${pr:-unpinned}"; head_="cargo install --locked${pr:+ --rev $pr} --git $U"
  line_case "post-branch-$lab" "$pr" fail "$head_ --branch main restact"
  line_case "post-tag-$lab" "$pr" fail "$head_ --tag v1 restact"
  line_case "post-rev-$lab" "$pr" fail "$head_ --rev $RC restact"
  line_case "post-features-$lab" "$pr" fail "$head_ --features x restact"
  line_case "post-branch-eq-$lab" "$pr" fail "$head_ --branch=main restact"
  line_case "post-control-$lab" "$pr" pass "$head_ --root $XR/${pr:-head} restact"
  # --force is not part of the canonical command, in either order, nor is -f.
  line_case "force-$lab" "$pr" fail "$head_ --force restactd"
  line_case "root-force-$lab" "$pr" fail "$head_ --root $XR/${pr:-head} --force restact"
  line_case "short-force-$lab" "$pr" fail "$head_ -f restact"
  line_case "force-root-order-$lab" "$pr" fail "$head_ --force --root $XR/${pr:-head} restact"
  # Other spellings of the program word are refused too, never skipped.
  line_case "exe-$lab" "$pr" fail "cargo.exe install --locked${pr:+ --rev $pr} --git $U restact"
  # shellcheck disable=SC2016 # the literal text of a shell variable in a doc
  line_case "var-$lab" "$pr" fail '$CARGO'" install --locked${pr:+ --rev $pr} --git $U restact"
  # Two commands on one line: the line holds --git and an & outside any one span, so it fails.
  line_case "break-$lab" "$pr" fail "cargo install --git https://github.com/other/x thing && $head_ restact"
  # A segment naming our repository and `cargo` must be the exact command, `install` word or not.
  line_case "noinstall-$lab" "$pr" fail "cargo doc --git $U"
  # Nothing but the exact command is accepted: a crate spelled cargo, a second command, a
  # bare word, a glued separator all hide a trailing flag from a parser.
  line_case "crate-cargo-$lab" "$pr" fail "$head_ restact cargo --branch main"
  line_case "crate-cargo-install-$lab" "$pr" fail "$head_ restact cargo install --tag v1"
  line_case "quoted-cargo-$lab" "$pr" fail "\"cargo\" install --locked${pr:+ --rev $pr} --git $U restact"
  # shellcheck disable=SC2016 # the literal text of a shell expansion in a doc
  line_case "cargo-var-default-$lab" "$pr" fail '"${CARGO:-cargo}"'" install --locked${pr:+ --rev $pr} --git $U restact"
  line_case "binstall-$lab" "$pr" fail "cargo-binstall --git $U restact"
  line_case "extra-word-$lab" "$pr" fail "$head_ restact main"
  # Runs of spaces and tabs collapse before the match.
  line_case "twospace-$lab" "$pr" pass "cargo  install --locked${pr:+ --rev $pr} --git $U restact"
  line_case "separated-$lab" "$pr" fail "$head_ restact;--branch main"
  line_case "glued-url-$lab" "$pr" fail "${head_};--branch main restact"
  # A double-backtick span with a nested command substitution.
  mkdir -p "$CONS/nested-$lab/plugins"
  good="cargo install --locked${pr:+ --rev $pr} --git $U restact"
  # shellcheck disable=SC2016 # literal backticks
  printf 'Good: `%s`.\n\nNested: ``%s `echo --branch main` ``.\n' "$good" "$head_ restact" >"$CONS/nested-$lab/plugins/README.md"
  check_case "nested-$lab" "$pr" fail "a double-backtick span with a nested command substitution, $lab"
  # A fenced exact line passes; the next line, which names no repository, is not judged with it.
  mkdir -p "$CONS/fence-$lab/plugins"
  printf '%s\n' '```sh' "$head_ restact" 'restact --version' '```' >"$CONS/fence-$lab/plugins/README.md"
  check_case "fence-$lab" "$pr" pass "a fenced exact line, then restact --version on the next line, $lab"
done
# raw_case <name> <pins-rev> <expect> <label> <line>...: a good command beside the given raw lines.
raw_case() {
  local name="$1" pr="$2" want="$3" label="$4" d good; shift 4
  d="$CONS/$name/plugins"; mkdir -p "$d"
  good="cargo install --locked${pr:+ --rev $pr} --git $U restact"
  # shellcheck disable=SC2016 # the backticks are Markdown
  { printf 'Good: `%s`.\n\n' "$good"; printf '%s\n' "$@"; } >"$d/README.md"
  check_case "$name" "$pr" "$want" "$label"
}
# The checker reads raw lines, not Markdown: a command is a whole line, or the one span on it.
for pr in "" "$RA"; do
  lab="${pr:+pinned}${pr:-unpinned}"; head_="cargo install --locked${pr:+ --rev $pr} --git $U"; c_="$head_ restact"
  # Prose fragments around a span join into a command.
  # shellcheck disable=SC2016 # literal backticks throughout: Markdown, not substitution
  {
    raw_case "span-mid-$lab" "$pr" fail "text, a span, then the crate: $lab" "$head_ \`--branch main\` restact"
    raw_case "cmd-then-span-$lab" "$pr" fail "the command, then a span: $lab" "$c_ \`--branch main\`"
    raw_case "span-two-$lab" "$pr" fail "two spans on one line: $lab" "\`$c_\` \`--branch main\`"
    raw_case "span-flag-outside-$lab" "$pr" fail "a canonical span with --branch outside it: $lab" "\`$c_\` --branch main"
    raw_case "span-three-$lab" "$pr" fail "a command across three adjacent spans: $lab" "\`cargo install --locked --git\` \`$U\` \`restact\`"
  }
  # A free-text --root carries flags past a parser.
  # shellcheck disable=SC2016
  raw_case "root-ifs-$lab" "$pr" fail "--root with \${IFS}: $lab" "$head_ --root $XR/head"'${IFS}--branch${IFS}main restact'
  raw_case "root-brace-$lab" "$pr" fail "--root with brace expansion: $lab" "$head_ --root /c/{a,b}/cargo-install/head restact"
  raw_case "root-quote-semi-$lab" "$pr" fail "--root with a quoted ;, bare line: $lab" "$head_ --root \"x restact;\" restact --branch=main"
  # shellcheck disable=SC2016
  raw_case "root-quote-span-$lab" "$pr" fail "--root with a quoted ;, in a span: $lab" "\`$head_ --root \"x restact;\" restact --branch=main\`"
  raw_case "root-squote-$lab" "$pr" fail "--root in single quotes: $lab" "$head_ --root '/c/cargo-install/head' restact"
  raw_case "root-dquote-$lab" "$pr" fail "--root in double quotes: $lab" "$head_ --root \"/c/cargo-install/head\" restact"
  raw_case "root-home-$lab" "$pr" fail "--root with \$HOME: $lab" "$head_ --root \$HOME/cargo-install/head restact"
  raw_case "root-bslash-$lab" "$pr" fail "--root with a backslash: $lab" "$head_ --root /c\\ d/cargo-install/head restact"
  raw_case "root-tilde-$lab" "$pr" fail "--root under ~: $lab" "$head_ --root ~/x/cargo-install/${pr:-head} restact"
  raw_case "root-xdg-$lab" "$pr" pass "the XDG --root literal: $lab" "$head_ --root \"\${XDG_CACHE_HOME:-\$HOME/.cache}\"/restact/restact/cargo-install/${pr:-head} restact"
  raw_case "root-xdg-key-$lab" "$pr" fail "the XDG --root literal with another key: $lab" "$head_ --root \"\${XDG_CACHE_HOME:-\$HOME/.cache}\"/restact/restact/cargo-install/zzz restact"
  raw_case "root-xdg-other-$lab" "$pr" fail "the XDG --root with another variable: $lab" "$head_ --root \"\${XDG_DATA_HOME:-\$HOME/.cache}\"/restact/restact/cargo-install/${pr:-head} restact"
  # Fence parsing differs between Markdown readers; a line is judged alone.
  raw_case "fence-oneline-$lab" "$pr" fail "a single-line triple-backtick span: $lab" "\`\`\`$c_\`\`\`"
  raw_case "fence-closer-$lab" "$pr" fail "an info-string closer holding a command: $lab" '```' "\`\`\` $c_ --branch main" '```'
  # shellcheck disable=SC2016
  raw_case "url-var-$lab" "$pr" fail "--git \"\$R\": $lab" 'cargo install --locked --git "$R" restact'
  raw_case "url-splitquote-$lab" "$pr" fail "the URL split by quotes: $lab" "cargo install --locked --git https://github.com/stack\"\"umi/restactd restact"
  raw_case "crates-io-$lab" "$pr" fail "a crates.io install: $lab" "cargo install restact"
  raw_case "crates-io-span-$lab" "$pr" fail "a crates.io install in a span: $lab" "Use \`cargo install --locked restactd\`."
  raw_case "bslash-$lab" "$pr" fail "a backslash continuation: $lab" '```sh' "$head_ \\" 'restact' '```'
  # CRLF: the \r is stripped, then the line is judged like any other.
  d="$CONS/crlf-$lab/plugins"; mkdir -p "$d"; printf '%s\r\n' "$c_" >"$d/README.md"; check_case "crlf-$lab" "$pr" pass "a CRLF fenced exact line: $lab"
  printf '%s --branch main\r\n' "$c_" >"$d/README.md"; check_case "crlf-$lab" "$pr" fail "a CRLF line with a flag after the crate: $lab"
  # Quote and list markers are stripped from the front of a line.
  # shellcheck disable=SC2016
  for mark in '' '> ' '>> ' '- ' '* ' '+ ' '1. ' '12) ' '  - ' '> - '; do
    raw_case "mark-${mark//[^a-z0-9]/_}-$lab" "$pr" pass "a command after the marker '$mark': $lab" "$mark\`$c_\`" "${mark}$c_"
  done
  raw_case "mark-bad-$lab" "$pr" fail "a marker with no space is text before the command: $lab" "-$c_"
  # Text around the one span may not carry any of the forbidden characters or words.
  # shellcheck disable=SC1003,SC2016 # a lone backslash and dollar are the characters under test
  for bad in '$' '{' '}' ';' '|' '&' '\' '--' 'stackumi' 'STACKUMI' '<code' '<pre' '`'; do  # internal-refs:allow
    # shellcheck disable=SC2016
    raw_case "out-$(printf '%s' "$bad" | od -An -tx1 | tr -d ' \n')-$lab" "$pr" fail "text '$bad' before the span: $lab" "see $bad here \`$c_\`"
    # shellcheck disable=SC2016
    raw_case "outa-$(printf '%s' "$bad" | od -An -tx1 | tr -d ' \n')-$lab" "$pr" fail "text '$bad' after the span: $lab" "\`$c_\` and $bad more"
  done
  # shellcheck disable=SC2016
  raw_case "out-ok-$lab" "$pr" pass "plain text around the span: $lab" "Run \`$c_\` to install it (Linux, macOS)."
  # The hex alphabet and length of --rev, and the backtick count.
  for badrev in "${RA%?}g" "${RA%?}" "${RA}a" "$(printf '%s' "$RA" | tr a A)"; do
    raw_case "hex-${#badrev}-${badrev: -1}-$lab" "$pr" fail "--rev $badrev: $lab" "cargo install --locked --rev $badrev --git $U restact"
  done
  # shellcheck disable=SC2016
  raw_case "tick1-$lab" "$pr" fail "one backtick: $lab" "\`$c_"
  # shellcheck disable=SC2016
  raw_case "tick3-$lab" "$pr" fail "three backticks: $lab" "\`$c_\` \`"
  # Triggers: a repo link that names no install, cargo or --git is only prose.
  raw_case "prose-link-$lab" "$pr" pass "a repo link in prose: $lab" "The source is at $U, see the releases."
  raw_case "prose-install-$lab" "$pr" fail "install beside the repo name: $lab" "Install from $U now."
  raw_case "prose-noinstall-$lab" "$pr" pass "cargo and restact with no install: $lab" "Run cargo build to compile restact."
  raw_case "prose-nocargo-$lab" "$pr" pass "install restact with no cargo: $lab" "Install restact from the release page."
  raw_case "prose-git-$lab" "$pr" fail "--git alone: $lab" "pass --git to cargo"
  # No --root: the rev check is the only thing between a wrong pin and a green run.
  line_case "norev-other-$lab" "$pr" fail "cargo install --locked --rev $RB --git $U restact"
  line_case "norev-none-$lab" "$pr" "$([ -n "$pr" ] && echo fail || echo pass)" "cargo install --locked --git $U restact"
  # A backslash at the end of the previous line carries flags into the next one.
  # shellcheck disable=SC1003 # the trailing backslash is the text under test
  raw_case "cont-branch-$lab" "$pr" fail "a --branch line continued into the command: $lab" 'cargo install --branch main \' "$c_"
  # shellcheck disable=SC1003
  raw_case "cont-env-$lab" "$pr" fail "an env assignment continued into the command: $lab" 'CARGO_NET_GIT_FETCH_WITH_CLI=true \' "$c_"
  # The trigger also looks at the line with quotes, backslashes and entities removed.
  obf="c\"\"argo i\"\"nstall --locked --g\"\"it $U --branch main restact"
  raw_case "obf-quote-$lab" "$pr" fail "quotes spliced into the words: $lab" "$obf"
  raw_case "obf-quote-span-$lab" "$pr" fail "quotes spliced into the words, in a span: $lab" "\`$obf\`"
  raw_case "obf-bslash-$lab" "$pr" fail "backslashes spliced into the words: $lab" "c\\argo i\\nstall --locked --g\\it $U --branch main restact"
  raw_case "obf-entity-$lab" "$pr" fail "entities spliced into the words: $lab" "c&#97;rgo &#105;nstall --locked --g&#105;t $U --branch main restact"
  raw_case "obf-entity-hex-$lab" "$pr" fail "hex entities spliced into the words: $lab" "c&#x61;rgo &#x69;nstall --locked --g&#x69;t $U --branch main restact"
  # Only the XDG literal is a --root.
  line_case "root-plain-$lab" "$pr" fail "$head_ --root /c/cargo-install/${pr:-head} restact"
  # Trigger arms.
  raw_case "trig-repo-cargo-$lab" "$pr" fail "the repo and cargo with no install: $lab" "Build with cargo from $U."
  raw_case "trig-upper-$lab" "$pr" fail "an upper-case repo name beside install: $lab" "Install from https://github.com/Restact/RestactD now."
  raw_case "trig-xrestact-$lab" "$pr" pass "xrestact is not the word restact: $lab" "Run cargo install xrestact to try it."
  raw_case "trig-lookalike-$lab" "$pr" fail "a lookalike host: $lab" "cargo install --locked${pr:+ --rev $pr} --git https://githubxcom/restact/restactd restact"
  raw_case "ws-tab-$lab" "$pr" pass "a tab inside a bare command: $lab" "cargo install"$'\t'"--locked${pr:+ --rev $pr} --git $U restact"
  raw_case "ws-dbl-$lab" "$pr" pass "a double space inside a bare command: $lab" "cargo install --locked${pr:+  --rev $pr} --git $U  restact"
  raw_case "ws-tab-span-$lab" "$pr" pass "a tab inside a span: $lab" "\`cargo install"$'\t'"--locked${pr:+ --rev $pr} --git $U restact\`"
  raw_case "ws-dbl-span-$lab" "$pr" pass "a double space inside a span: $lab" "\`cargo  install --locked${pr:+ --rev $pr} --git $U  restact\`"
  # Byte-level handling: ASCII word rules, only space and tab stripped, a lone CR kept.
  raw_case "nonascii-$lab" "$pr" fail "a non-ASCII letter after restact: $lab" "cargo install restact"$'\xc3\xa9'
  raw_case "nbsp-$lab" "$pr" fail "a leading no-break space: $lab" $'\xc2\xa0'"$c_"
  raw_case "cr-mid-$lab" "$pr" fail "a lone CR inside the command: $lab" "cargo install --locked"$'\r'"${pr:+ --rev $pr} --git $U restact"
  raw_case "cr-after-$lab" "$pr" fail "a lone CR then more text after the command: $lab" "$c_"$'\rXYZ'
  # shellcheck disable=SC1003
  raw_case "cont-crlf-$lab" "$pr" fail "a CRLF --branch line continued into the command: $lab" 'cargo install --branch main \'$'\r' "$c_"$'\r'
  # Each of these has no plain cargo or --git: the decoded or spliced character alone triggers the line.
  raw_case "obf-git-entity-$lab" "$pr" fail "--git spelled with one entity: $lab" "--g&#105;t $U --branch main restact"
  raw_case "obf-git-entity-upperhex-$lab" "$pr" fail "--git with an upper-case X entity: $lab" "--g&#X69;t $U --branch main restact"
  raw_case "obf-git-entity-hexdigits-$lab" "$pr" fail "--git with an upper-case hex digit entity: $lab" "carg&#x6F; install restact"
  raw_case "obf-git-entity-long-$lab" "$pr" fail "--git with an over-long entity: $lab" "--g&#x0000000069;t $U --branch main restact"
  raw_case "obf-git-entity-nonascii-$lab" "$pr" fail "--git beside a non-ASCII entity: $lab" "--g&#105;t $U --branch main restact&#233;"
  raw_case "obf-squote-$lab" "$pr" fail "single quotes spliced into the words: $lab" "c''argo i''nstall --locked --g''it $U --branch main restact"
  raw_case "obf-upper-$lab" "$pr" fail "upper-case words with spliced quotes: $lab" "C\"\"ARGO I\"\"NSTALL --locked --G\"\"IT $U --branch main restact"
  raw_case "obf-named-quot-$lab" "$pr" fail "&quot; spliced into the words: $lab" "c&quot;&quot;argo i&quot;&quot;nstall --locked --g&quot;&quot;it $U --branch main restact"
  raw_case "obf-named-apos-$lab" "$pr" fail "&apos; spliced into the words: $lab" "c&apos;&apos;argo i&apos;&apos;nstall --locked --g&apos;&apos;it $U --branch main restact"
  # Near-misses of the one allowed --root.
  xk="${pr:-head}"
  raw_case "root-near-xcache-$lab" "$pr" fail "the XDG root with Xcache: $lab" "$head_ --root \"\${XDG_CACHE_HOME:-\$HOME/Xcache}\"/restact/restact/cargo-install/$xk restact"
  raw_case "root-near-xhome-$lab" "$pr" fail "the XDG root with XHOME: $lab" "$head_ --root \"\${XDG_CACHE_HOME:-\$XHOME/.cache}\"/restact/restact/cargo-install/$xk restact"
  raw_case "root-near-quote-$lab" "$pr" fail "the XDG root with no closing quote: $lab" "$head_ --root \"\${XDG_CACHE_HOME:-\$HOME/.cache}/restact/restact/cargo-install/$xk restact"
  raw_case "root-two-$lab" "$pr" fail "two --root flags: $lab" "$head_ --root $XR/$xk --root $XR/$xk restact"
done
# No install commands at all is a failure of its own, not a pass.
mkdir -p "$CONS/zero/plugins"
printf 'Nothing to install here.\n' >"$CONS/zero/plugins/README.md"
if "$UPDATER" v9.9.9-fixture --check --rev "$RA" --checksums-file "$REPO_ROOT/plugins/tools/testdata/checksums-fixture.txt" \
  --pins-file "$PINS_RA" --docs-dir "$CONS/zero/plugins" >/dev/null 2>"$CONS/zero.err"; then
  fail "a docs dir with no install commands passed --check"
elif grep -q 'no cargo install' "$CONS/zero.err"; then
  pass "a docs dir with no install commands fails --check, saying so"
else
  fail "a docs dir with no install commands failed --check for another reason: $(cat "$CONS/zero.err")"
fi
# A command split across lines is refused: the line holding --git or the URL is not the command.
mkdir -p "$CONS/wrap/plugins"
printf '%s\n' 'Inline: `cargo install' "--locked --rev $RA --git $U restact\`." '' '> Quoted: `cargo install' "> --locked --rev $RA --git $U restactd\`." >"$CONS/wrap/plugins/README.md"
check_case wrap "$RA" fail "a pinned command wrapped right after cargo install, inline and quoted"
printf '%s\n' 'Inline: `cargo install' "--locked --git $U restact\`." >"$CONS/wrap/plugins/README.md"
check_case wrap "$RA" fail "an unpinned command wrapped right after cargo install"
if [ "$(ti_count "$CONS/c-match/plugins")" -eq 3 ]; then
  pass "install-line consistency: the oracle counts the fixture's 3 commands (prose with a repo link counts for nothing)"
else
  fail "install-line consistency: expected 3 commands in the fixture, the oracle counts $(ti_count "$CONS/c-match/plugins")"
fi

# The committed tree: its docs agree with its committed pins file, and the floor of real
# install commands holds (3 skill lines, the README --root block and the README fallback
# command; a docs line that only describes the command counts too, so a floor of 5).
REAL_PROBLEMS="$(ti_problems "$REPO_ROOT/plugins" "$REPO_ROOT/plugins/restact-client/mcp/restact-pins.env")"
if [ -z "$REAL_PROBLEMS" ]; then
  pass "the plugin docs' cargo install lines agree with the committed pins file"
else
  fail "plugin docs disagree with the committed pins file: $REAL_PROBLEMS"
fi
if [ -z "$(install_line_problems "$REPO_ROOT/plugins" "$REPO_ROOT/plugins/restact-client/mcp/restact-pins.env")" ]; then
  pass "the production reader accepts the committed docs too"
else
  fail "the production reader rejects the committed docs: $(install_line_problems "$REPO_ROOT/plugins" "$REPO_ROOT/plugins/restact-client/mcp/restact-pins.env")"
fi
REAL_COUNT="$(ti_count "$REPO_ROOT/plugins")"
if [ "$REAL_COUNT" -ge 5 ]; then
  pass "the plugin docs carry at least 5 cargo install commands of ours ($REAL_COUNT found)"
else
  fail "expected at least 5 cargo install commands in the plugin docs, found $REAL_COUNT"
fi

if [ "$FAILURES" -gt 0 ]; then
  echo "test-restact-bootstrap: $FAILURES failure(s)" >&2
  exit 1
fi
echo "test-restact-bootstrap: all checks passed"
