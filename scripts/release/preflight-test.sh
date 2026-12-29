#!/usr/bin/env bash
# Tests for scripts/release/preflight.sh (restact#485 T10; design release.md 7.6, the 2026-10-29 cut).
#
# Contract pinned here:
#   preflight.sh --tag vX.Y.Z[-pre]          a tag run: the tag must be v + the workspace version
#   preflight.sh --dispatch-version X.Y.Z    a workflow_dispatch rehearsal: the input stands in for the tag
#   stdout, on success only, exactly two GITHUB_OUTPUT lines:  version=X.Y.Z  and  prerelease=true|false
#   failure: exit 1 with `preflight: <reason>` on stderr and NOTHING on stdout (a half-written
#   GITHUB_OUTPUT must not be possible); usage error: exit 2.
# The tree is the one the script lives in (<root>/scripts/release/), like bump-version.sh; the tests
# copy the scripts into a fixture git repo with a bare `origin`, so "the commit is on main" is real.
# r1 review (the 2026-10-29 orchestrator decision): a workflow_dispatch version is the workspace version
# or an X.Y.Z-dev label (what build-target.sh can stamp), and its notes come from `## [X.Y.Z]` when that section exists and
# else from `## [Unreleased]` (still non-empty); a TAG stays strict (workspace match, non-empty
# `## [X.Y.Z]` for a final).
# The checks: the tag is well formed, equals the workspace version, `bump-version.sh --check` passes,
# the CHANGELOG has a non-empty section (final: `## [X.Y.Z]`; candidate: `## [Unreleased]`), and the
# tagged commit is an ancestor of origin/main, `make check-notices` passes (the committed third-party notices are current), and (a tag run) the restact-client plugin pins are empty on the first v* tag
# and filled, consistent and strictly shaped once another v* tag exists. The SDK checks of design 7.6 are out of the 0.1.0 cut.
set -u
export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=scripts/release/lib-fixture.sh
. "$HERE/lib-fixture.sh"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/preflight-test.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

pass=0; fail=0
ok()  { pass=$((pass + 1)); printf 'ok   %s\n' "$1"; }
bad() { fail=$((fail + 1)); printf 'FAIL %s\n' "$1"; [ -n "${2:-}" ] && printf '     %s\n' "$2"; }

if [ ! -x "$HERE/preflight.sh" ]; then
  bad "scripts/release/preflight.sh exists and is executable"
  printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1
fi

# A stub gh answers `gh release list` from $GHST/list.json (or fails when $GHST/fail exists) and logs every call, so a run can
# be shown to have called gh, or never to have.
mkdir -p "$TMP/ghbin" "$TMP/ghst"
cat > "$TMP/ghbin/gh" <<'GHEOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$GHST/calls"
if [ "${1:-}" = release ] && [ "${2:-}" = list ]; then
  [ -f "$GHST/fail" ] && { echo 'gh: HTTP 500: Server Error' >&2; exit 1; }
  jqx=""; for ((i = 1; i <= $#; i++)); do case "${!i}" in --jq|-q) j=$((i + 1)); jqx="${!j}" ;; esac; done
  if [ -n "$jqx" ]; then jq -r "$jqx" < "$GHST/list.json"; else cat "$GHST/list.json"; fi
  exit 0
fi
echo "stub gh: unexpected call $*" >&2; exit 1
GHEOF
chmod +x "$TMP/ghbin/gh"
command -v jq >/dev/null 2>&1 || { bad "the test needs jq on PATH"; printf '\n%d passed, %d failed\n' "$pass" "$fail"; exit 1; }
GHST="$TMP/ghst"; export GHST
ghlist() { # ghlist ITEM... : the repository's releases. ITEM is TAG (a published prerelease), TAG:np (not a prerelease) or TAG:dr (a draft)
  local out="" sep="" it pre dr
  rm -f "$GHST/fail" "$GHST/calls"; : > "$GHST/calls"
  for it in "$@"; do
    pre=true; dr=false
    case "$it" in *:np) pre=false ;; *:dr) dr=true ;; esac
    out="$out$sep{\"tagName\":\"${it%%:*}\",\"isPrerelease\":$pre,\"isDraft\":$dr}"; sep=","
  done
  printf '[%s]\n' "$out" > "$GHST/list.json"
}
PF_UNSET=NOPE_UNSET
pf() { # pf REPO ARGS... -> OUT ERR RC ; the stub gh first on PATH, GH_TOKEN and GH_REPO set unless PF_UNSET names one
  local d="$1"; shift
  local e=(PATH="$TMP/ghbin:$PATH")
  [ "$PF_UNSET" = GH_TOKEN ] || e+=(GH_TOKEN=tok)
  [ "$PF_UNSET" = GH_REPO ] || e+=(GH_REPO=acme/widgets)
  OUT="$( cd "$d" && env -u GH_TOKEN -u GH_REPO "${e[@]}" ./scripts/release/preflight.sh "$@" 2>"$TMP/err" )"; RC=$?
  ERR="$(cat "$TMP/err")"
}
ghlist
# expect_ok DESC REPO ARGS... -- VERSION PRERELEASE
expect_ok() {
  local desc="$1" d="$2"; shift 2
  local args=() ver pre
  while [ "$1" != -- ]; do args+=("$1"); shift; done
  shift; ver="$1"; pre="$2"
  pf "$d" "${args[@]}"
  if [ "$RC" -eq 0 ] && [ "$OUT" = "$(printf 'version=%s\nprerelease=%s' "$ver" "$pre")" ]; then ok "$desc"
  else bad "$desc" "rc=$RC stdout=[$OUT] stderr=[$ERR]"; fi
}
# expect_refused DESC REPO WORD ARGS... : exit 1, stderr names WORD (case-insensitive), stdout empty
expect_refused() {
  local desc="$1" d="$2" word="$3"; shift 3
  pf "$d" "$@"
  if [ "$RC" -eq 1 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -qiE -- "$word"; then ok "$desc"
  else bad "$desc" "rc=$RC (want 1) stdout=[$OUT] (want empty) stderr=[$ERR] (want /$word/)"; fi
}

# ---- accepted: the happy paths --------------------------------------------------------------------
R="$(fx_repo "$TMP" final 0.1.0 final)"
expect_ok "a final tag on a bumped, on-main tree passes and prints version and prerelease=false" "$R" --tag v0.1.0 -- 0.1.0 false
expect_ok "a dispatch rehearsal with the matching version passes" "$R" --dispatch-version 0.1.0 -- 0.1.0 false
R="$(fx_repo "$TMP" upg 0.1.0 upgrading)"
expect_ok "a section with an Upgrading subsection still passes" "$R" --tag v0.1.0 -- 0.1.0 false
R="$(fx_repo "$TMP" rc 0.1.0-rc.1 rc)"
expect_ok "a candidate tag passes on a non-empty [Unreleased] and is marked prerelease" "$R" --tag v0.1.0-rc.1 -- 0.1.0-rc.1 true
expect_ok "a candidate dispatch rehearsal is marked prerelease" "$R" --dispatch-version 0.1.0-rc.1 -- 0.1.0-rc.1 true
# preflight only reads: the fixture tree is exactly as committed afterwards.
if [ -z "$(cd "$R" && git status --porcelain)" ]; then ok "preflight leaves the tree untouched"; else bad "preflight edited the tree" "$(cd "$R" && git status --porcelain)"; fi

# ---- refused: tag shape ---------------------------------------------------------------------------
R="$(fx_repo "$TMP" shape 0.1.0 final)"
expect_refused "a tag without the v prefix is refused" "$R" 'tag|v' --tag 0.1.0
expect_refused "a non-version tag is refused" "$R" 'tag|version' --tag vnext
# push-images.sh publishes only X.Y.Z and X.Y.Z-rc.N: a tag run must not accept any other prerelease and fail late (PR-3 review M5).
for badpre in 0.1.0-beta.1 0.1.0-rc 0.1.0-rc.1.2 0.1.0-alpha; do
  expect_refused "a tag with the prerelease $badpre is refused (only -rc.N publishes)" "$(fx_repo "$TMP" "pre-$badpre" "$badpre" rc)" 'rc|prerelease' --tag "v$badpre"
done
expect_refused "a leading-zero version is refused" "$R" 'tag|version' --tag v01.1.0
expect_refused "a two-part version is refused" "$R" 'tag|version' --tag v0.1
expect_refused "an empty tag is refused" "$R" 'tag|version' --tag v
# Security: the tag is attacker-influenced text that ends up in GITHUB_OUTPUT. A newline must not
# smuggle a second output line, and nothing may reach stdout on a refusal.
expect_refused "a tag carrying a newline and a forged output line is refused with nothing on stdout" "$R" 'tag|version' --tag "$(printf 'v0.1.0\nprerelease=false')"
expect_refused "a tag carrying shell metacharacters is refused" "$R" 'tag|version' --tag 'v0.1.0;touch${IFS}pwned'
if [ ! -e "$R/pwned" ]; then ok "a metacharacter tag executes nothing"; else bad "a metacharacter tag created a file"; fi
expect_refused "a dispatch input with the v prefix is refused" "$R" 'version' --dispatch-version v0.1.0

# ---- refused: tag versus the tree -----------------------------------------------------------------
expect_refused "a tag that differs from the workspace version is refused, naming both" "$R" '0\.1\.1.*0\.1\.0|0\.1\.0.*0\.1\.1' --tag v0.1.1
expect_refused "a final tag on a candidate-versioned tree is refused" "$(fx_repo "$TMP" rcfinal 0.1.0-rc.1 rc)" '0\.1\.0.*0\.1\.0-rc\.1|0\.1\.0-rc\.1.*0\.1\.0' --tag v0.1.0
# A tag is strict about the tree; a dispatch is not (r1): see the dispatch block below.

# ---- refused: CHANGELOG ---------------------------------------------------------------------------
expect_refused "a final tag with no [X.Y.Z] CHANGELOG section is refused" "$(fx_repo "$TMP" cl-missing 0.1.0 missing)" 'changelog' --tag v0.1.0
expect_refused "a final tag with an empty [X.Y.Z] section is refused" "$(fx_repo "$TMP" cl-empty 0.1.0 empty)" 'changelog' --tag v0.1.0
expect_refused "a final tag with a whitespace-only [X.Y.Z] section is refused" "$(fx_repo "$TMP" cl-blank 0.1.0 blank)" 'changelog' --tag v0.1.0
expect_refused "a [0.1.0-rc.1] section does not satisfy v0.1.0" "$(fx_repo "$TMP" cl-prefix 0.1.0 prefix)" 'changelog' --tag v0.1.0
expect_refused "a candidate with an empty [Unreleased] section is refused" "$(fx_repo "$TMP" cl-rcempty 0.1.0-rc.1 rc-empty)" 'changelog|unreleased' --tag v0.1.0-rc.1


# ---- dispatch versions (r1): shape only, and [Unreleased] stands in for a missing [X.Y.Z] ----------
# A dispatch on a 0.0.0 workspace whose notes live under [Unreleased] passes: no workspace match.
R="$(fx_repo "$TMP" d-zero 0.0.0 missing)"
expect_ok "a -dev dispatch on a 0.0.0 workspace falls back to a non-empty [Unreleased] and passes" "$R" --dispatch-version 0.1.0-dev -- 0.1.0-dev true
expect_ok "a dispatch of the workspace version itself falls back to [Unreleased] and passes" "$R" --dispatch-version 0.0.0 -- 0.0.0 false
expect_refused "a dispatch version that differs from the workspace version is refused before any build" "$R" 'workspace version' --dispatch-version 0.2.0
expect_refused "a candidate dispatch that is not the workspace version is refused" "$R" 'workspace version' --dispatch-version 0.2.0-rc.1
# An empty [Unreleased] still fails, naming the CHANGELOG.
expect_refused "a dispatch with an empty [Unreleased] and no [X.Y.Z] is refused" "$(fx_repo "$TMP" d-empty 0.0.0 rc-empty)" 'changelog|unreleased' --dispatch-version 0.1.0-dev
expect_refused "a dispatch with an empty [X.Y.Z] and no usable fallback is refused" "$(fx_repo "$TMP" d-blank 0.0.0 empty)" 'changelog|unreleased' --dispatch-version 0.1.0-dev
# The shape is still enforced, and nothing reaches stdout on a refusal.
R="$(fx_repo "$TMP" d-shape 0.0.0 missing)"
expect_refused "a dispatch input with shell metacharacters is refused with nothing on stdout" "$R" 'version' --dispatch-version '0.1.0;touch${IFS}pwned'
if [ ! -e "$R/pwned" ]; then ok "a metacharacter dispatch input executes nothing"; else bad "a metacharacter dispatch input created a file"; fi
expect_refused "a dispatch input carrying a newline and a forged output line is refused with nothing on stdout" "$R" 'version' --dispatch-version "$(printf '0.1.0\nprerelease=false')"
expect_refused "a dispatch input with a v prefix is still refused" "$R" 'version' --dispatch-version v0.1.0
expect_refused "a two-part dispatch input is refused" "$R" 'version' --dispatch-version 0.1
# A TAG stays strict: the same 0.0.0 tree with [Unreleased] only does NOT release v0.1.0.
expect_refused "a final tag with no [X.Y.Z] section is refused even though [Unreleased] is non-empty" "$R" 'changelog|0\.1\.0' --tag v0.1.0
expect_refused "a tag on a 0.0.0 workspace is refused for the version mismatch, naming both" "$(fx_repo "$TMP" d-tagmis 0.0.0 final)" '0\.1\.0.*0\.0\.0|0\.0\.0.*0\.1\.0' --tag v0.1.0

# ---- refused: lockstep drift (bump-version.sh --check) --------------------------------------------
R="$(fx_repo "$TMP" lock 0.1.0 final)"
( cd "$R" && sed 's/^version = "0.1.0"$/version = "0.0.9"/;' Cargo.lock > Cargo.lock.new && mv Cargo.lock.new Cargo.lock \
  && git -c user.name=t -c user.email=t@example.invalid commit -qam drift && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
expect_refused "a member's Cargo.lock entry out of step is refused (the bump-version check runs)" "$R" 'bump-version|Cargo\.lock|lock' --tag v0.1.0
R="$(fx_repo "$TMP" req 0.1.0 final)"
( cd "$R" && sed 's/version = "=0.1.0"/version = "=0.0.9"/' Cargo.toml > Cargo.toml.new && mv Cargo.toml.new Cargo.toml \
  && git -c user.name=t -c user.email=t@example.invalid commit -qam drift && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
expect_refused "an exact internal requirement out of step is refused" "$R" 'bump-version|requires|Cargo\.toml' --tag v0.1.0
R="$(fx_repo "$TMP" drift-doc 0.1.0 final)"
printf '# restact\n\nVERSION=0.0.9\n' > "$R/cli/README.md"
expect_refused "a crate README that names another version is refused" "$R" 'cli/README\.md' --tag v0.1.0

# ---- refused: the committed third-party notices are stale (make check-notices) ----------------------
R="$(fx_repo "$TMP" notices 0.1.0 final)"
( cd "$R" && : > notices-fail && git add notices-fail && git -c user.name=t -c user.email=t@example.invalid commit -qm stale-notices \
  && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
expect_refused "a tag with stale third-party notices is refused (make check-notices runs)" "$R" 'notices' --tag v0.1.0
expect_refused "a dispatch rehearsal with stale third-party notices is refused" "$R" 'notices' --dispatch-version 0.1.0
expect_refused "a nightly with stale third-party notices is refused" "$R" 'notices' --nightly --ref refs/heads/main --date 20261121

# ---- refused: the commit is not on main -----------------------------------------------------------
R="$(fx_repo "$TMP" offmain 0.1.0 final)"
( cd "$R" && git checkout -q -b side && echo x > extra.txt && git add extra.txt \
  && git -c user.name=t -c user.email=t@example.invalid commit -qm "side only" ) >/dev/null 2>&1
expect_refused "a tag on a commit that is not an ancestor of origin/main is refused" "$R" 'main' --tag v0.1.0
# The same commit once main contains it passes (the refusal above is about ancestry, not the tree).
( cd "$R" && git push -q origin side:main && git fetch -q origin ) >/dev/null 2>&1
expect_ok "the same tree passes once origin/main contains the commit" "$R" --tag v0.1.0 -- 0.1.0 false

# ---- usage ----------------------------------------------------------------------------------------
R="$(fx_repo "$TMP" usage 0.1.0 final)"
pf "$R"
if [ "$RC" -eq 2 ] && [ -z "$OUT" ]; then ok "no arguments is a usage error (exit 2)"; else bad "no arguments" "rc=$RC stdout=[$OUT] stderr=[$ERR]"; fi
pf "$R" --tag v0.1.0 --dispatch-version 0.1.0
if [ "$RC" -eq 2 ] && [ -z "$OUT" ]; then ok "--tag together with --dispatch-version is a usage error (exit 2)"; else bad "both modes" "rc=$RC stdout=[$OUT] stderr=[$ERR]"; fi

# ---- nightly: preflight.sh --nightly --ref REF [--skip-unchanged] [--date YYYYMMDD] -----------------
# A nightly is a prerelease of main: it keeps the lockstep check and, for refs/heads/main, the ancestry check;
# it skips the CHANGELOG section and the exact-version rule. Tags come from the
# local repository (nightly-D, then nightly-D.2, nightly-D.3, ...).
GIT_T=(git -c user.name=t -c user.email=t@example.invalid)
tag_at() { # tag_at REPO TAG [REV] [annotated]
  if [ "${4:-}" = annotated ]; then "${GIT_T[@]}" -C "$1" tag -a -m nightly "$2" "${3:-HEAD}"; else "${GIT_T[@]}" -C "$1" tag "$2" "${3:-HEAD}"; fi
}
advance() { # advance REPO : a new commit on main, pushed
  ( cd "$1" && echo "$RANDOM" >> bump.txt && git add bump.txt && "${GIT_T[@]}" commit -qm more && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
}
# expect_nightly DESC REPO VERSION TAG ARGS... : exit 0, stdout exactly the four lines, in order
expect_nightly() {
  local desc="$1" d="$2" ver="$3" tag="$4"; shift 4
  pf "$d" --nightly "$@"
  if [ "$RC" -eq 0 ] && [ "$OUT" = "$(printf 'version=%s\nprerelease=true\ntag=%s\nskip=false' "$ver" "$tag")" ]; then ok "$desc"
  else bad "$desc" "rc=$RC stdout=[$OUT] want version=$ver prerelease=true tag=$tag skip=false; stderr=[$ERR]"; fi
}
expect_skip() { # expect_skip DESC REPO TAGWORD ARGS... : exit 0, stdout exactly skip=true, stderr names the tag
  local desc="$1" d="$2" tag="$3"; shift 3
  pf "$d" --nightly "$@"
  if [ "$RC" -eq 0 ] && [ "$OUT" = "skip=true" ] && printf '%s' "$ERR" | grep -q -- "$tag"; then ok "$desc"
  else bad "$desc" "rc=$RC stdout=[$OUT] (want exactly skip=true) stderr=[$ERR] (want it to name $tag)"; fi
}
expect_usage() { # expect_usage DESC REPO ARGS... : exit 2, nothing on stdout
  local desc="$1" d="$2"; shift 2
  pf "$d" "$@"
  # The usage text must list the new mode: otherwise an old script, which refuses every unknown option, would pass.
  if [ "$RC" -eq 2 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -q -- '--nightly'; then ok "$desc"; else bad "$desc" "rc=$RC (want 2) stdout=[$OUT] stderr=[$ERR] (want the usage text to name --nightly)"; fi
}
D=20261112 MAIN=refs/heads/main

N="$(fx_repo "$TMP" n-none 0.1.0 rc-empty)"
expect_nightly "nightly: no earlier tag gives the bare tag, version = workspace version + -nightly.D" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --date $D
if [ -z "$(cd "$N" && git status --porcelain)" ] && [ -z "$(cd "$N" && git tag -l 'nightly-*')" ]; then ok "nightly: preflight creates no tag and leaves the tree untouched"; else bad "nightly: preflight wrote a tag or edited the tree"; fi
expect_nightly "nightly: an empty [Unreleased] and no [X.Y.Z] section does not fail it (the CHANGELOG is not checked)" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --date $D

N="$(fx_repo "$TMP" n-2 0.1.0 rc-empty)"; tag_at "$N" "nightly-$D"
expect_nightly "nightly: the bare tag exists, the next is .2" "$N" "0.1.0-nightly.$D.2" "nightly-$D.2" --ref $MAIN --date $D
N="$(fx_repo "$TMP" n-3 0.1.0 rc-empty)"; tag_at "$N" "nightly-$D"; tag_at "$N" "nightly-$D.2"
expect_nightly "nightly: bare and .2 exist, the next is .3" "$N" "0.1.0-nightly.$D.3" "nightly-$D.3" --ref $MAIN --date $D
N="$(fx_repo "$TMP" n-only2 0.1.0 rc-empty)"; tag_at "$N" "nightly-$D.2"
expect_nightly "nightly: only .2 exists, the next is .3 (largest N + 1)" "$N" "0.1.0-nightly.$D.3" "nightly-$D.3" --ref $MAIN --date $D
N="$(fx_repo "$TMP" n-ten 0.1.0 rc-empty)"; for n in 2 3 4 5 6 7 8 9 10; do tag_at "$N" "nightly-$D.$n"; done
expect_nightly "nightly: N is compared as a number (.10 is larger than .9)" "$N" "0.1.0-nightly.$D.11" "nightly-$D.11" --ref $MAIN --date $D
N="$(fx_repo "$TMP" n-other 0.1.0 rc-empty)"; tag_at "$N" "nightly-20261111"; tag_at "$N" "nightly-20261111.4"; tag_at "$N" "nightly-20261113"
expect_nightly "nightly: tags of other dates do not number today's" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --date $D
N="$(fx_repo "$TMP" n-bad 0.1.0 rc-empty)"
for t in nightly-2026111x nightly-2026111 nightly-$D.0 nightly-$D.01 nightly-$D.x nightly-$D.2.3 nightly-$D-extra xnightly-$D nightly-foo v0.1.0 "nightly-${D}x"; do tag_at "$N" "$t"; done
expect_nightly "nightly: malformed nightly-* tags and other tags are ignored" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --date $D
N="$(fx_repo "$TMP" n-badnext 0.1.0 rc-empty)"; tag_at "$N" "nightly-$D"; tag_at "$N" "nightly-$D.9x"; tag_at "$N" "nightly-$D.99999x"
expect_nightly "nightly: a malformed .Nx tag does not move the counter" "$N" "0.1.0-nightly.$D.2" "nightly-$D.2" --ref $MAIN --date $D
N="$(fx_repo "$TMP" n-annot 0.1.0 rc-empty)"; tag_at "$N" "nightly-$D" HEAD annotated
expect_nightly "nightly: an annotated tag counts like a lightweight one" "$N" "0.1.0-nightly.$D.2" "nightly-$D.2" --ref $MAIN --date $D
N="$(fx_repo "$TMP" n-date 0.1.0 rc-empty)"
t0="$(date -u +%Y%m%d)"; pf "$N" --nightly --ref $MAIN; t1="$(date -u +%Y%m%d)"
if [ "$RC" -eq 0 ] && { [ "$OUT" = "$(printf 'version=0.1.0-nightly.%s\nprerelease=true\ntag=nightly-%s\nskip=false' "$t0" "$t0")" ] || [ "$OUT" = "$(printf 'version=0.1.0-nightly.%s\nprerelease=true\ntag=nightly-%s\nskip=false' "$t1" "$t1")" ]; }; then ok "nightly: --date defaults to today in UTC"; else bad "nightly: --date defaults to today in UTC" "rc=$RC stdout=[$OUT] stderr=[$ERR]"; fi

# --skip-unchanged compares HEAD with the commit of the newest PUBLISHED nightly (a non-draft prerelease named nightly-D[.N], by
# date, then N, bare = 1; never creation order). A tag without a release, a draft or a non-prerelease never makes a run skip.
N="$(fx_repo "$TMP" s-same 0.1.0 rc-empty)"; tag_at "$N" "nightly-20261110"; ghlist nightly-20261110
expect_skip "skip-unchanged: HEAD at the newest published nightly prints exactly skip=true and names the tag" "$N" nightly-20261110 --ref $MAIN --skip-unchanged --date $D
if grep -q 'release list' "$GHST/calls" && grep -q -- '--limit 1000' "$GHST/calls" && grep 'release list' "$GHST/calls" | grep -q 'tagName,isPrerelease,isDraft'; then ok "skip-unchanged asks gh release list --limit 1000 --json tagName,isPrerelease,isDraft"; else bad "skip-unchanged must call gh release list --limit 1000 --json tagName,isPrerelease,isDraft" "calls=[$(cat "$GHST/calls")]"; fi
ghlist nightly-20261110
expect_nightly "skip-unchanged absent: a nightly at HEAD still builds (the next number)" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --date $D
if [ ! -s "$GHST/calls" ]; then ok "without --skip-unchanged gh is never called, even with GH_TOKEN set"; else bad "without --skip-unchanged gh must never be called" "calls=[$(cat "$GHST/calls")]"; fi
ghlist nightly-20261110; advance "$N"
expect_nightly "skip-unchanged: HEAD moved since the newest published nightly, it builds" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --skip-unchanged --date $D
N="$(fx_repo "$TMP" s-none 0.1.0 rc-empty)"; ghlist
expect_nightly "skip-unchanged: no published nightly at all builds" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --skip-unchanged --date $D
N="$(fx_repo "$TMP" s-annot 0.1.0 rc-empty)"; tag_at "$N" "nightly-20261110" HEAD annotated; ghlist nightly-20261110
expect_skip "skip-unchanged: an annotated tag is peeled to its commit" "$N" nightly-20261110 --ref $MAIN --skip-unchanged --date $D
# Creation order is not recency: the newest by name is on HEAD, an older name was created last on an older commit.
N="$(fx_repo "$TMP" s-order 0.1.0 rc-empty)"; A="$(cd "$N" && git rev-parse HEAD)"; advance "$N"
tag_at "$N" "nightly-20261112.3" HEAD; tag_at "$N" "nightly-20261112.2" "$A"; tag_at "$N" "nightly-20261111" "$A"
ghlist nightly-20261111 nightly-20261112.2 nightly-20261112.3
expect_skip "skip-unchanged: the newest is chosen by date then N, not by when the tag was created" "$N" "nightly-20261112.3" --ref $MAIN --skip-unchanged --date 20261113
ghlist nightly-20261112.3 nightly-20261111 nightly-20261112.2
expect_skip "skip-unchanged: the order of the release list does not matter" "$N" "nightly-20261112.3" --ref $MAIN --skip-unchanged --date 20261113
N="$(fx_repo "$TMP" s-num 0.1.0 rc-empty)"; A="$(cd "$N" && git rev-parse HEAD)"; advance "$N"
tag_at "$N" "nightly-20261112.10" HEAD; tag_at "$N" "nightly-20261112.9" "$A"; ghlist nightly-20261112.9 nightly-20261112.10
expect_skip "skip-unchanged: N is compared as a number (.10 is newer than .9)" "$N" "nightly-20261112.10" --ref $MAIN --skip-unchanged --date 20261113
N="$(fx_repo "$TMP" s-bare 0.1.0 rc-empty)"; A="$(cd "$N" && git rev-parse HEAD)"; advance "$N"
tag_at "$N" "nightly-20261112" HEAD; tag_at "$N" "nightly-20261112.2" "$A"; ghlist nightly-20261112 nightly-20261112.2
expect_nightly "skip-unchanged: the bare tag counts as 1, so .2 on an older commit is newest and it builds" "$N" "0.1.0-nightly.20261113" "nightly-20261113" --ref $MAIN --skip-unchanged --date 20261113
N="$(fx_repo "$TMP" s-mal 0.1.0 rc-empty)"; tag_at "$N" "nightly-2026111x"; tag_at "$N" "nightly-foo"; ghlist nightly-2026111x nightly-foo
expect_nightly "skip-unchanged: published releases with a malformed nightly-* name at HEAD are not nightlies" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --skip-unchanged --date $D
N="$(fx_repo "$TMP" s-mal2 0.1.0 rc-empty)"; A="$(cd "$N" && git rev-parse HEAD)"; advance "$N"; tag_at "$N" "nightly-2026111x"; tag_at "$N" "nightly-20261110" "$A"; ghlist nightly-2026111x nightly-20261110
expect_nightly "skip-unchanged: a malformed release at HEAD does not hide that the newest real nightly is older" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --skip-unchanged --date $D
# Orphans: a tag with no release is ignored by the comparison, but numbering still counts it.
N="$(fx_repo "$TMP" s-orph1 0.1.0 rc-empty)"; A="$(cd "$N" && git rev-parse HEAD)"; advance "$N"
tag_at "$N" "nightly-20261110" HEAD; tag_at "$N" "nightly-20261113" "$A"; ghlist nightly-20261110
expect_skip "skip-unchanged: an orphan tag (no release) at another commit is ignored, the newest published one is at HEAD" "$N" nightly-20261110 --ref $MAIN --skip-unchanged --date 20261114
N="$(fx_repo "$TMP" s-orph2 0.1.0 rc-empty)"; A="$(cd "$N" && git rev-parse HEAD)"; advance "$N"
tag_at "$N" "nightly-$D" HEAD; tag_at "$N" "nightly-20261110" "$A"; ghlist nightly-20261110
expect_nightly "skip-unchanged: an orphan tag at HEAD does not skip (the newest published one is older) and still counts for numbering" "$N" "0.1.0-nightly.$D.2" "nightly-$D.2" --ref $MAIN --skip-unchanged --date $D
# A draft, a non-prerelease and a non-matching name at HEAD never skip.
for kind in dr np; do
  lbl=draft; [ "$kind" = np ] && lbl=non-prerelease
  N="$(fx_repo "$TMP" "s-$kind" 0.1.0 rc-empty)"; tag_at "$N" "nightly-20261110"; ghlist "nightly-20261110:$kind"
  expect_nightly "skip-unchanged: a $lbl release at HEAD never skips" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --skip-unchanged --date $D
  N="$(fx_repo "$TMP" "s-$kind-old" 0.1.0 rc-empty)"; A="$(cd "$N" && git rev-parse HEAD)"; advance "$N"; tag_at "$N" "nightly-20261110" "$A"; tag_at "$N" "nightly-20261111" HEAD
  ghlist nightly-20261110 "nightly-20261111:$kind"
  expect_nightly "skip-unchanged: a newer $lbl at HEAD is ignored, the older published nightly is not at HEAD, so it builds" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --skip-unchanged --date $D
done
N="$(fx_repo "$TMP" s-nm 0.1.0 rc-empty)"; tag_at "$N" "nightly-foo"; ghlist nightly-foo
expect_nightly "skip-unchanged: a non-matching name (nightly-foo) at HEAD never skips" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --skip-unchanged --date $D
# The newest published nightly's tag is missing locally: build (the safe direction), with a stderr note naming it.
N="$(fx_repo "$TMP" s-miss 0.1.0 rc-empty)"; ghlist nightly-20261110
pf "$N" --nightly --ref $MAIN --skip-unchanged --date $D
if [ "$RC" -eq 0 ] && [ "$OUT" = "$(printf 'version=0.1.0-nightly.%s\nprerelease=true\ntag=nightly-%s\nskip=false' "$D" "$D")" ] && printf '%s' "$ERR" | grep -q 'nightly-20261110'; then ok "skip-unchanged: a published nightly whose tag is missing locally builds, with a stderr note naming it"
else bad "skip-unchanged: a published nightly missing locally builds with a note" "rc=$RC stdout=[$OUT] stderr=[$ERR]"; fi
# gh failures and missing credentials are errors, never "no releases".
N="$(fx_repo "$TMP" s-fail 0.1.0 rc-empty)"; ghlist; : > "$GHST/fail"
expect_refused "skip-unchanged: a gh failure is refused (an API error is never read as no releases)" "$N" 'preflight|gh|release' --nightly --ref $MAIN --skip-unchanged --date $D
if [ -s "$GHST/calls" ]; then ok "the failing gh was actually called"; else bad "the failing gh was never called"; fi
ghlist
for v in GH_TOKEN GH_REPO; do
  PF_UNSET=$v; expect_refused "skip-unchanged: a missing $v is refused, naming it" "$N" "$v" --nightly --ref $MAIN --skip-unchanged --date $D; PF_UNSET=NOPE_UNSET
done
# Without --skip-unchanged neither variable is needed.
PF_UNSET=GH_TOKEN; expect_nightly "nightly without --skip-unchanged needs no GH_TOKEN" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --date $D; PF_UNSET=NOPE_UNSET

# The ref rule: only refs/heads/main publishes, so only it must be an ancestor of origin/main.
N="$(fx_repo "$TMP" r-main 0.1.0 rc-empty)"
( cd "$N" && git checkout -q -b side && echo x > extra.txt && git add extra.txt && "${GIT_T[@]}" commit -qm side ) >/dev/null 2>&1
expect_refused "nightly: refs/heads/main on a commit that is not an ancestor of origin/main is refused" "$N" 'main' --nightly --ref $MAIN --date $D
pf "$N" --nightly --ref refs/heads/feature --date $D
if [ "$RC" -eq 0 ] && [ "$OUT" = "$(printf 'version=0.1.0-nightly.%s\nprerelease=true\ntag=nightly-%s\nskip=false' "$D" "$D")" ] \
   && printf '%s\n' "$ERR" | grep -qxF 'preflight: refs/heads/feature is not main: built, never published'; then ok "nightly: another ref off main builds, with a one-line stderr note that it is never published"
else bad "nightly: another ref off main builds, with a stderr note" "rc=$RC stdout=[$OUT] stderr=[$ERR]"; fi
pf "$N" --nightly --ref refs/tags/v9 --date $D
if [ "$RC" -eq 0 ] && printf '%s\n' "$ERR" | grep -qxF 'preflight: refs/tags/v9 is not main: built, never published'; then ok "nightly: the note names whichever ref was given"; else bad "nightly: the note names the ref" "rc=$RC stderr=[$ERR]"; fi
N="$(fx_repo "$TMP" r-ok 0.1.0 rc-empty)"
pf "$N" --nightly --ref $MAIN --date $D
if [ "$RC" -eq 0 ] && ! printf '%s' "$ERR" | grep -q 'never published'; then ok "nightly: refs/heads/main on main prints no never-published note"; else bad "nightly: main prints no note" "rc=$RC stderr=[$ERR]"; fi
pf "$N" --nightly --ref refs/heads/feature --date $D
if [ "$RC" -eq 0 ] && printf '%s\n' "$ERR" | grep -qxF 'preflight: refs/heads/feature is not main: built, never published'; then ok "nightly: another ref that IS on main still gets the note (it never publishes)"; else bad "nightly: note on a non-main ref" "rc=$RC stderr=[$ERR]"; fi
# Every other check still runs for a non-main ref.
N="$(fx_repo "$TMP" r-lock 0.1.0 rc-empty)"
( cd "$N" && sed 's/^version = "0.1.0"$/version = "0.0.9"/;' Cargo.lock > Cargo.lock.new && mv Cargo.lock.new Cargo.lock \
  && "${GIT_T[@]}" commit -qam drift && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
expect_refused "nightly: lockstep drift is refused (bump-version.sh --check still runs)" "$N" 'bump-version|Cargo\.lock|lock' --nightly --ref $MAIN --date $D
expect_refused "nightly: lockstep drift is refused for a non-main ref too" "$N" 'bump-version|Cargo\.lock|lock' --nightly --ref refs/heads/feature --date $D
# No exact-version rule applies, so a plain 0.0.0 workspace is fine. A -dev or any other label than rc.N is refused here, early:
# publish-nightly.sh takes a nightly of X.Y.Z or X.Y.Z-rc.N only, so another build would die after the whole build.
N="$(fx_repo "$TMP" r-ws 0.0.0 missing)"
expect_nightly "nightly: a 0.0.0 workspace gives 0.0.0-nightly.D" "$N" "0.0.0-nightly.$D" "nightly-$D" --ref $MAIN --date $D
for wsv in 0.1.0-dev 0.1.0-beta; do
  N="$(fx_repo "$TMP" "r-ws-$wsv" "$wsv" missing)"
  expect_refused "nightly: a $wsv workspace is refused (only an X.Y.Z or X.Y.Z-rc.N base can be published)" "$N" "$wsv" --nightly --ref $MAIN --date $D
done
# Stdout stays empty on every failure (a half-written GITHUB_OUTPUT must not be possible).
N="$(fx_repo "$TMP" r-nomain 0.1.0 rc-empty)"
( cd "$N" && git update-ref -d refs/remotes/origin/main ) >/dev/null 2>&1
expect_refused "nightly: an unfetched origin/main is refused for refs/heads/main" "$N" 'origin/main' --nightly --ref $MAIN --date $D

# Usage errors (exit 2, nothing on stdout).
N="$(fx_repo "$TMP" u-n 0.1.0 rc-empty)"
expect_usage "nightly usage: --nightly without --ref" "$N" --nightly --date $D
expect_usage "nightly usage: --ref without a value" "$N" --nightly --ref
expect_usage "nightly usage: --nightly with --tag" "$N" --nightly --ref $MAIN --tag v0.1.0
expect_usage "nightly usage: --tag then --nightly" "$N" --tag v0.1.0 --nightly --ref $MAIN
expect_usage "nightly usage: --nightly with --dispatch-version" "$N" --nightly --ref $MAIN --dispatch-version 0.1.0
expect_usage "nightly usage: --dispatch-version then --nightly" "$N" --dispatch-version 0.1.0 --nightly --ref $MAIN
expect_usage "nightly usage: --ref without --nightly" "$N" --tag v0.1.0 --ref $MAIN
expect_usage "nightly usage: --skip-unchanged without --nightly" "$N" --tag v0.1.0 --skip-unchanged
expect_usage "nightly usage: --skip-unchanged with --dispatch-version" "$N" --dispatch-version 0.1.0 --skip-unchanged
expect_usage "nightly usage: --date without --nightly" "$N" --tag v0.1.0 --date $D
for bd in 2026111 202611123 2026111x abcdefgh "" "2026-11-12"; do
  expect_usage "nightly usage: --date '$bd' is not 8 digits" "$N" --nightly --ref $MAIN --date "$bd"
done
expect_usage "nightly usage: --nightly twice" "$N" --nightly --nightly --ref $MAIN
expect_usage "nightly usage: an unknown option next to --nightly" "$N" --nightly --ref $MAIN --bogus
# ---- the pins guard: once a release exists, a v* tag needs filled, consistent restact-client pins -----
# The pins name a published release, so they land in a commit after that tag; a later tag with empty pins would ship a
# bootstrap that builds unpinned HEAD. Only the first v* tag may carry empty pins. Reasons name the pins and the fix.
H40a="$(printf 'a%.0s' $(seq 1 40))"; H64a="$(printf 'a%.0s' $(seq 1 64))"; H64b="$(printf 'b%.0s' $(seq 1 64))"; H64c="$(printf 'c%.0s' $(seq 1 64))"
pr_tag() { # pr_tag REPO TAG : an annotated tag at HEAD, then a new commit on main so later tags and the pins commit sit after it
  tag_at "$1" "$2" HEAD annotated; advance "$1"
}
pr_commit() { git -C "$1" rev-parse "$2^{commit}"; } # the commit an annotated tag points at
pr_repo() { # pr_repo NAME TAG... : a 0.1.0 tree (v0.1.0 is the tag being released, not yet created) with earlier annotated tags
  local n="$1" t r; shift
  r="$(fx_repo "$TMP" "$n" 0.1.0 final)"
  for t in "$@"; do pr_tag "$r" "$t"; done
  printf '%s' "$r"
}
# pr_pins REPO TAG X A D : pins naming TAG with its true commit, then the given digests
pr_pins() { fx_pins "$1" "$2" "$(pr_commit "$1" "$2")" "$3" "$4" "$5"; }
pins_refused() { # pins_refused DESC REPO [WORD] : a v0.1.0 tag run is refused, naming the pins (and WORD)
  expect_refused "$1" "$2" "pins${3:+.*$3|$3.*pins}" --tag v0.1.0
}

# 1. the first release: no other v* tag, empty pins
R="$(fx_repo "$TMP" pg-first 0.1.0 final)"
expect_ok "pins: the first v* tag passes with empty pins" "$R" --tag v0.1.0 -- 0.1.0 false
# 2. an earlier v* tag, empty pins
R="$(pr_repo pg-empty v0.0.9)"
expect_refused "pins: an earlier v* tag and empty pins is refused, naming the fix" "$R" 'update-restact-pins\.sh' --tag v0.1.0
pins_refused "pins: the refusal names the pins file" "$R"
# 3. an earlier tag, consistent pins
R="$(pr_repo pg-ok v0.0.9)"; pr_pins "$R" v0.0.9 "$H64a" "$H64b" "$H64c"
expect_ok "pins: an earlier tag with filled, consistent pins passes" "$R" --tag v0.1.0 -- 0.1.0 false
# 4. the pins tag does not exist
R="$(pr_repo pg-ghost v0.0.9)"; fx_pins "$R" v0.0.8 "$(pr_commit "$R" v0.0.9)" "$H64a" "$H64b" "$H64c"
pins_refused "pins: a pins tag that names no tag is refused" "$R" 'v0\.0\.8'
# 5. the pins tag is the tag being released
R="$(pr_repo pg-self v0.0.9)"; tag_at "$R" v0.1.0 HEAD annotated
fx_pins "$R" v0.1.0 "$(pr_commit "$R" v0.1.0)" "$H64a" "$H64b" "$H64c"
pins_refused "pins: pins naming the tag being released are refused" "$R" 'v0\.1\.0'
# 6. the rev: the tag object, another commit, not 40-hex, uppercase
R="$(pr_repo pg-rev v0.0.9)"
fx_pins "$R" v0.0.9 "$(git -C "$R" rev-parse v0.0.9)" "$H64a" "$H64b" "$H64c"
pins_refused "pins: a rev that is the annotated tag object, not its commit, is refused" "$R" 'rev'
fx_pins "$R" v0.0.9 "$(git -C "$R" rev-parse HEAD)" "$H64a" "$H64b" "$H64c"
pins_refused "pins: a rev that is another commit is refused" "$R" 'rev'
for badrev in abc123 "${H40a}a" "$(pr_commit "$R" v0.0.9 | tr a-f A-F)" ""; do
  fx_pins "$R" v0.0.9 "$badrev" "$H64a" "$H64b" "$H64c"
  pins_refused "pins: a rev of [$badrev] (not 40 lowercase hex, or empty) is refused" "$R" 'rev'
done
# 7. the digests: each empty, short, uppercase
R="$(pr_repo pg-sha v0.0.9)"; PC="$(pr_commit "$R" v0.0.9)"
for bad in "" "${H64a%?}" "$(printf 'A%.0s' $(seq 1 64))"; do
  fx_pins "$R" v0.0.9 "$PC" "$bad" "$H64b" "$H64c"; pins_refused "pins: x86_64 linux digest [$bad] is refused" "$R" 'SHA256_X86_64_UNKNOWN_LINUX_GNU'
  fx_pins "$R" v0.0.9 "$PC" "$H64a" "$bad" "$H64c"; pins_refused "pins: aarch64 linux digest [$bad] is refused" "$R" 'SHA256_AARCH64_UNKNOWN_LINUX_GNU'
  fx_pins "$R" v0.0.9 "$PC" "$H64a" "$H64b" "$bad"; pins_refused "pins: aarch64 darwin digest [$bad] is refused" "$R" 'SHA256_AARCH64_APPLE_DARWIN'
done
# 8. only an earlier rc tag counts as a release
R="$(pr_repo pg-rc v0.0.9-rc.1)"
pins_refused "pins: an earlier rc tag with empty pins is refused" "$R"
pr_pins "$R" v0.0.9-rc.1 "$H64a" "$H64b" "$H64c"
expect_ok "pins: pins naming that earlier rc tag, consistent, pass" "$R" --tag v0.1.0 -- 0.1.0 false
# 9. nightly-* tags are not releases
R="$(fx_repo "$TMP" pg-nightly 0.1.0 final)"; tag_at "$R" nightly-20261110 HEAD annotated; tag_at "$R" nightly-20261111
expect_ok "pins: only nightly-* tags and empty pins passes (the first release)" "$R" --tag v0.1.0 -- 0.1.0 false
# 10. any earlier tag will do, not only the latest
R="$(pr_repo pg-two v0.0.8 v0.0.9)"; pr_pins "$R" v0.0.8 "$H64a" "$H64b" "$H64c"
expect_ok "pins: pins naming the older of two earlier tags, consistent, pass" "$R" --tag v0.1.0 -- 0.1.0 false
# 11. the other modes are untouched
R="$(pr_repo pg-modes v0.0.9)"
expect_ok "pins: --dispatch-version with an earlier tag and empty pins is unchanged" "$R" --dispatch-version 0.1.0 -- 0.1.0 false
expect_nightly "pins: --nightly with an earlier tag and empty pins is unchanged" "$R" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --date $D
# 12. the pins file is data, never sourced: a command substitution as the tag value is not a plain tag name
R="$(pr_repo pg-data v0.0.9)"; MARK="$TMP/pins-marker"
fx_pins "$R" "\$(touch $MARK)" "$(pr_commit "$R" v0.0.9)" "$H64a" "$H64b" "$H64c"
expect_refused "pins: a command substitution as the tag is refused as not a plain tag name" "$R" 'pins.*not a plain' --tag v0.1.0
if [ ! -e "$MARK" ]; then ok "pins: the substitution in the tag never ran"; else bad "pins: the pins file was sourced (the marker exists)"; fi
# the bootstrap sources the file, so anything but the five assignments, blank lines and comments is refused unread
pr_edit() { # pr_edit REPO SED_EXPR : edit the committed pins file in place, then commit, push and fetch
  ( cd "$1" && sed -i "$2" "$FX_PINS_REL" && git add -A && "${GIT_T[@]}" commit -qm pins-edit && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
}
R="$(pr_repo pg-inject v0.0.9)"; MARK="$TMP/pins-marker2"; pr_pins "$R" v0.0.9 "$H64a" "$H64b" "$H64c"
( cd "$R" && printf 'touch %s\n' "$MARK" >> "$FX_PINS_REL" && git add -A && "${GIT_T[@]}" commit -qm inject && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
expect_refused "pins: an extra command line in the pins file is refused" "$R" 'pins.*(unexpected|line)' --tag v0.1.0
pr_edit "$R" "\$d"
pr_edit "$R" "s|^SHA256_AARCH64_APPLE_DARWIN=.*|SHA256_AARCH64_APPLE_DARWIN=\"\$(touch $MARK)\"|"
expect_refused "pins: a command substitution as a digest is refused" "$R" 'SHA256_AARCH64_APPLE_DARWIN' --tag v0.1.0
if [ ! -e "$MARK" ]; then ok "pins: neither the extra line nor the digest substitution ran"; else bad "pins: the pins file was sourced (the marker exists)"; fi
# 13. strictness: the guard must read the file as the bootstrap sources it
R="$(pr_repo pg-crlf v0.0.9)"; pr_pins "$R" v0.0.9 "$H64a" "$H64b" "$H64c"; pr_edit "$R" 's/$/\r/'
expect_refused "pins: a CRLF pins file is refused" "$R" 'pins.*carriage|carriage.*pins' --tag v0.1.0
R="$(pr_repo pg-dup v0.0.9)"; pr_pins "$R" v0.0.9 "$H64a" "$H64b" "$H64c"
( cd "$R" && { printf '\n'; fx_pins_file "$TMP/pg-dup-empty.env" "" "" "" "" ""; cat "$TMP/pg-dup-empty.env"; } >> "$FX_PINS_REL" \
  && git add -A && "${GIT_T[@]}" commit -qm dup && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
expect_refused "pins: a filled block followed by a duplicate empty block is refused" "$R" 'RESTACT_MCP_RELEASE_TAG.*exactly one' --tag v0.1.0
R="$(pr_repo pg-trail v0.0.9)"; pr_pins "$R" v0.0.9 "$H64a" "$H64b" "$H64c"
pr_edit "$R" 's|^\(SHA256_X86_64_UNKNOWN_LINUX_GNU="[0-9a-f]*"\).*|\1x|'
expect_refused "pins: bytes after the closing quote of a digest are refused" "$R" 'SHA256_X86_64_UNKNOWN_LINUX_GNU.*malformed' --tag v0.1.0
R="$(pr_repo pg-quote v0.0.9)"; pr_pins "$R" v0.0.9 "$H64a" "$H64b" "$H64c"
pr_edit "$R" "s|^SHA256_AARCH64_UNKNOWN_LINUX_GNU=.*|SHA256_AARCH64_UNKNOWN_LINUX_GNU='$H64b'|"
expect_refused "pins: a single-quoted digest is refused as malformed" "$R" 'SHA256_AARCH64_UNKNOWN_LINUX_GNU.*malformed' --tag v0.1.0
pr_edit "$R" "s|^SHA256_AARCH64_UNKNOWN_LINUX_GNU=.*|SHA256_AARCH64_UNKNOWN_LINUX_GNU=$H64b|"
expect_refused "pins: an unquoted digest is refused as malformed" "$R" 'SHA256_AARCH64_UNKNOWN_LINUX_GNU.*malformed' --tag v0.1.0
R="$(pr_repo pg-quote-tag v0.0.9)"; pr_pins "$R" v0.0.9 "$H64a" "$H64b" "$H64c"
pr_edit "$R" "s|^RESTACT_MCP_RELEASE_TAG=.*|RESTACT_MCP_RELEASE_TAG=''|"
expect_refused "pins: a single-quoted empty tag is malformed, not reported as empty" "$R" 'RESTACT_MCP_RELEASE_TAG.*malformed' --tag v0.1.0
# 13b. bytes bash would not parse as the guard does: NUL hides a stray line from grep, VT and FF are not blanks to bash
R="$(pr_repo pg-nul v0.0.9)"; MARK="$TMP/pins-marker3"; pr_pins "$R" v0.0.9 "$H64a" "$H64b" "$H64c"
( cd "$R" && printf '# a\0b\ntouch %s\n' "$MARK" >> "$FX_PINS_REL" && git add -A && "${GIT_T[@]}" commit -qm nul && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
expect_refused "pins: a NUL byte in the pins file is refused" "$R" 'pins.*NUL' --tag v0.1.0
if [ ! -e "$MARK" ]; then ok "pins: the NUL file's stray line never ran"; else bad "pins: the NUL file's stray line ran (the marker exists)"; fi
for ws in v f; do
  R="$(pr_repo "pg-ws-$ws" v0.0.9)"; pr_pins "$R" v0.0.9 "$H64a" "$H64b" "$H64c"
  pr_edit "$R" "s|^\(SHA256_AARCH64_APPLE_DARWIN=\"[0-9a-f]*\"\).*|\1\\$ws# ; touch $MARK|"
  expect_refused "pins: [\\$ws] before a trailing comment is refused" "$R" 'SHA256_AARCH64_APPLE_DARWIN.*malformed' --tag v0.1.0
  pr_edit "$R" "s|^\(SHA256_AARCH64_APPLE_DARWIN=\"[0-9a-f]*\"\).*|\1|"
  ( cd "$R" && printf "\\$ws# ; touch %s\n" "$MARK" >> "$FX_PINS_REL" && git add -A && "${GIT_T[@]}" commit -qm ws && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
  expect_refused "pins: a line led by [\\$ws] and a comment is refused" "$R" 'pins.*unexpected' --tag v0.1.0
done
if [ ! -e "$MARK" ]; then ok "pins: neither the VT nor the FF line ran"; else bad "pins: a VT or FF line ran (the marker exists)"; fi
# the real committed file, UTF-8 header and trailing comments untouched
put_real() { # a missing source must fail loudly, or both cases would pass on the fixture's own empty file
  cp "$HERE/../../plugins/restact-client/mcp/restact-pins.env" "$1/$FX_PINS_REL" || { bad "pins: the committed pins file is where this test expects it"; return 1; }
  ( cd "$1" && git add -A && "${GIT_T[@]}" commit -qm real && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1; }
REAL_TAG="$(sed -n 's/^RESTACT_MCP_RELEASE_TAG="\([^"]*\)".*$/\1/p' "$HERE/../../plugins/restact-client/mcp/restact-pins.env")"
if [ -z "$REAL_TAG" ]; then # before the first release the committed file is empty
  R="$(fx_repo "$TMP" pg-real-first 0.1.0 final)"; put_real "$R"
  expect_ok "pins: the real committed pins file passes on the first v* tag" "$R" --tag v0.1.0 -- 0.1.0 false
  R="$(pr_repo pg-real-later v0.0.9)"; put_real "$R"
  expect_refused "pins: the real committed pins file, still empty, is refused once an earlier tag exists" "$R" 'pins.*update-restact-pins' --tag v0.1.0
else
  # The file names a published release whose commit no fixture holds, so only its rev becomes the fixture tag's commit.
  R="$(pr_repo pg-real-later "$REAL_TAG")"; put_real "$R"
  pr_edit "$R" "s|^RESTACT_MCP_RELEASE_REV=\"[^\"]*\"|RESTACT_MCP_RELEASE_REV=\"$(pr_commit "$R" "$REAL_TAG")\"|"
  expect_ok "pins: the real committed pins file passes once the tag it names exists" "$R" --tag v0.1.0 -- 0.1.0 false
  R="$(fx_repo "$TMP" pg-real-first 0.1.0 final)"; put_real "$R"
  expect_refused "pins: the real committed pins file, filled, is refused on a first v* tag" "$R" 'pins.*(filled|empty)' --tag v0.1.0
fi
# the tag value is restricted before it is used: git allows $ and backticks in tag names
# shellcheck disable=SC2016 # the dollar sign is the point: git allows it in a tag name
DTAG='v0.0.9$x'
R="$(pr_repo pg-dollar "$DTAG")"; fx_pins "$R" "$DTAG" "$(pr_commit "$R" "$DTAG")" "$H64a" "$H64b" "$H64c"
expect_refused "pins: an existing tag whose name holds a dollar sign is refused as a pins tag" "$R" 'pins.*not a plain' --tag v0.1.0
# 14. an ESC byte in the tag is refused and never echoed
R="$(pr_repo pg-esc v0.0.9)"; ESC="$(printf '\033')"
fx_pins "$R" "v0.0.8${ESC}[31m" "$(pr_commit "$R" v0.0.9)" "$H64a" "$H64b" "$H64c"
pf "$R" --tag v0.1.0
if [ "$RC" -eq 1 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -qi 'pins' && ! printf '%s%s' "$OUT" "$ERR" | grep -q "$ESC"; then
  ok "pins: an ESC byte in the pins tag is refused and reaches neither stream"
else bad "pins: an ESC byte in the pins tag" "rc=$RC stdout=[$OUT] stderr=[$ERR]"; fi
# 15. the pins file is missing while an earlier tag exists
R="$(pr_repo pg-nofile v0.0.9)"
( cd "$R" && git rm -q "$FX_PINS_REL" && "${GIT_T[@]}" commit -qm nopins && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
expect_refused "pins: a missing pins file with an earlier tag is refused, naming the file" "$R" 'restact-pins\.env' --tag v0.1.0
# 16. the first release must carry empty pins: filled values cannot name an earlier tag
R="$(fx_repo "$TMP" pg-first-filled 0.1.0 final)"; fx_pins "$R" v0.0.9 "$H40a" "$H64a" "$H64b" "$H64c"
expect_refused "pins: filled pins on the first v* tag are refused" "$R" 'pins.*(filled|empty)' --tag v0.1.0

# The existing modes still print exactly two lines (the nightly lines belong to --nightly alone).
R="$(fx_repo "$TMP" two 0.1.0 final)"
expect_ok "a tag run still prints exactly two lines" "$R" --tag v0.1.0 -- 0.1.0 false

# ---- nightly from a release-candidate workspace ----------------------------------------------------
# The label is dotted: with "-nightly" the last rc identifier turns alphanumeric and sorts after rc.2.
for rcv in 0.1.0-rc.1 0.1.0-rc.0 0.1.0-rc.12; do
  N="$(fx_repo "$TMP" "n-$rcv" "$rcv" rc-empty)"
  expect_nightly "nightly: a $rcv workspace gives $rcv.nightly.D" "$N" "$rcv.nightly.$D" "nightly-$D" --ref $MAIN --date $D
done
N="$(fx_repo "$TMP" n-rc-2 0.1.0-rc.1 rc-empty)"; tag_at "$N" "nightly-$D"
expect_nightly "nightly: an rc workspace's second nightly of a date is rc.1.nightly.D.2, tagged nightly-D.2" "$N" "0.1.0-rc.1.nightly.$D.2" "nightly-$D.2" --ref $MAIN --date $D
# Any other label is refused, and the message names both shapes a nightly accepts.
for lbl in beta.1 rc rc.01 rc.1.2 "rc.1.nightly.$D" dev; do
  N="$(fx_repo "$TMP" "n-no-$lbl" "0.1.0-$lbl" rc-empty)"
  pf "$N" --nightly --ref $MAIN --date $D
  if [ "$RC" -eq 1 ] && [ -z "$OUT" ] && printf '%s' "$ERR" | grep -q '^preflight: ' \
     && printf '%s' "$ERR" | grep -qE 'X\.Y\.Z([^-]|$)' && printf '%s' "$ERR" | grep -qF 'X.Y.Z-rc.N'; then
    ok "nightly: a 0.1.0-$lbl workspace is refused, naming both accepted shapes"
  else bad "nightly: a 0.1.0-$lbl workspace is refused, naming both accepted shapes" "rc=$RC stdout=[$OUT] stderr=[$ERR]"; fi
done
# Semver order of what preflight prints, by bump-version.sh's own comparator.
eval "$(sed -n '/^num_cmp()/,/^}/p;/^semver_cmp()/,/^}/p' "$HERE/bump-version.sh")"
lt() { semver_cmp "$1" "$2"; [ "$CMP" = -1 ]; }
N="$(fx_repo "$TMP" n-order 0.1.0-rc.1 rc-empty)"
pf "$N" --nightly --ref $MAIN --date $D; O1="$(printf '%s\n' "$OUT" | sed -n 's/^version=//p')"
tag_at "$N" "nightly-$D"
pf "$N" --nightly --ref $MAIN --date $D; O2="$(printf '%s\n' "$OUT" | sed -n 's/^version=//p')"
if [ -n "$O1" ] && [ -n "$O2" ] && lt 0.1.0-rc.1 "$O1" && lt "$O1" "$O2" && lt "$O2" 0.1.0-rc.2; then
  ok "nightly: rc.1 < its first nightly < its second < rc.2 in semver order"
else bad "nightly: rc.1 < its first nightly < its second < rc.2 in semver order" "first=[$O1] second=[$O2] stderr=[$ERR]"; fi

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
