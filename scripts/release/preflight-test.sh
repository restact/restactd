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
# tagged commit is an ancestor of origin/main. The SDK checks of design 7.6 are out of the 0.1.0 cut.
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

pf() { # pf REPO ARGS... -> OUT ERR RC
  local d="$1"; shift
  OUT="$( cd "$d" && ./scripts/release/preflight.sh "$@" 2>"$TMP/err" )"; RC=$?
  ERR="$(cat "$TMP/err")"
}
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

# ---- the release gate on the tag path ---------------------------------------------------------------
# A tree holding wit/http.wit with the readiness constant false is not taggable; a rehearsal does not check it.
R="$(fx_repo "$TMP" gate 0.1.0 final)"
mkdir -p "$R/wit" "$R/host/src/http_verb"
printf 'interface request {}\n' > "$R/wit/http.wit"
printf 'pub(crate) const VERB_HTTP_HANDLER_READY: bool = false;\n' > "$R/host/src/http_verb/mod.rs"
( cd "$R" && git add -A && git -c user.name=t -c user.email=t@example.invalid commit -q -m "wit" && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
expect_refused "a tag on a tree with wit/http.wit and an unfinished constant is refused" "$R" 'wit/http.wit' --tag v0.1.0
expect_ok "a dispatch rehearsal on that tree is not refused" "$R" --dispatch-version 0.1.0 -- 0.1.0 false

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
# it skips the CHANGELOG section, the exact-version rule and the tag-only release gate. Tags come from the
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

# --skip-unchanged: the newest nightly tag (date, then N, bare = 1; never creation order) on HEAD means nothing new.
N="$(fx_repo "$TMP" s-same 0.1.0 rc-empty)"; tag_at "$N" "nightly-20261110"
expect_skip "skip-unchanged: HEAD at the newest nightly prints exactly skip=true and names the tag" "$N" nightly-20261110 --ref $MAIN --skip-unchanged --date $D
expect_nightly "skip-unchanged absent: a nightly at HEAD still builds (the next number)" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --date $D
advance "$N"
expect_nightly "skip-unchanged: HEAD moved since the newest nightly, it builds" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --skip-unchanged --date $D
N="$(fx_repo "$TMP" s-none 0.1.0 rc-empty)"
expect_nightly "skip-unchanged: no nightly tag at all builds" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --skip-unchanged --date $D
N="$(fx_repo "$TMP" s-annot 0.1.0 rc-empty)"; tag_at "$N" "nightly-20261110" HEAD annotated
expect_skip "skip-unchanged: an annotated tag is peeled to its commit" "$N" nightly-20261110 --ref $MAIN --skip-unchanged --date $D
# Creation order is not recency: the newest by name is on HEAD, an older name was created last on an older commit.
N="$(fx_repo "$TMP" s-order 0.1.0 rc-empty)"; A="$(cd "$N" && git rev-parse HEAD)"; advance "$N"
tag_at "$N" "nightly-20261112.3" HEAD; tag_at "$N" "nightly-20261112.2" "$A"; tag_at "$N" "nightly-20261111" "$A"
expect_skip "skip-unchanged: the newest is chosen by date then N, not by when the tag was created" "$N" "nightly-20261112.3" --ref $MAIN --skip-unchanged --date 20261113
N="$(fx_repo "$TMP" s-num 0.1.0 rc-empty)"; A="$(cd "$N" && git rev-parse HEAD)"; advance "$N"
tag_at "$N" "nightly-20261112.10" HEAD; tag_at "$N" "nightly-20261112.9" "$A"
expect_skip "skip-unchanged: N is compared as a number (.10 is newer than .9)" "$N" "nightly-20261112.10" --ref $MAIN --skip-unchanged --date 20261113
N="$(fx_repo "$TMP" s-bare 0.1.0 rc-empty)"; A="$(cd "$N" && git rev-parse HEAD)"; advance "$N"
tag_at "$N" "nightly-20261112" HEAD; tag_at "$N" "nightly-20261112.2" "$A"
expect_nightly "skip-unchanged: the bare tag counts as 1, so .2 on an older commit is newest and it builds" "$N" "0.1.0-nightly.20261113" "nightly-20261113" --ref $MAIN --skip-unchanged --date 20261113
N="$(fx_repo "$TMP" s-mal 0.1.0 rc-empty)"; tag_at "$N" "nightly-2026111x"; tag_at "$N" "nightly-foo"
expect_nightly "skip-unchanged: malformed nightly-* tags at HEAD are not nightlies" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --skip-unchanged --date $D
N="$(fx_repo "$TMP" s-mal2 0.1.0 rc-empty)"; A="$(cd "$N" && git rev-parse HEAD)"; advance "$N"; tag_at "$N" "nightly-2026111x"; tag_at "$N" "nightly-20261110" "$A"
expect_nightly "skip-unchanged: a malformed tag at HEAD does not hide that the newest real nightly is older" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --skip-unchanged --date $D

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
# The tag-only release gate is skipped: a tree a tag refuses is still nightly-able.
N="$(fx_repo "$TMP" r-gate 0.1.0 rc-empty)"
mkdir -p "$N/wit" "$N/host/src/http_verb"
printf 'interface request {}\n' > "$N/wit/http.wit"
printf 'pub(crate) const VERB_HTTP_HANDLER_READY: bool = false;\n' > "$N/host/src/http_verb/mod.rs"
( cd "$N" && git add -A && "${GIT_T[@]}" commit -qm wit && git push -q origin main && git fetch -q origin ) >/dev/null 2>&1
expect_nightly "nightly: the tag-only release gate is not run" "$N" "0.1.0-nightly.$D" "nightly-$D" --ref $MAIN --date $D
# No exact-version rule applies, so a plain 0.0.0 workspace is fine. A workspace prerelease or -dev version is refused here, early:
# publish-nightly.sh accepts only X.Y.Z-nightly.<suffix>, so a build of 0.1.0-rc.1-nightly.D would die after the whole build.
N="$(fx_repo "$TMP" r-ws 0.0.0 missing)"
expect_nightly "nightly: a 0.0.0 workspace gives 0.0.0-nightly.D" "$N" "0.0.0-nightly.$D" "nightly-$D" --ref $MAIN --date $D
for wsv in 0.1.0-rc.1 0.1.0-dev 0.1.0-beta; do
  N="$(fx_repo "$TMP" "r-ws-$wsv" "$wsv" missing)"
  expect_refused "nightly: a $wsv workspace is refused (only a plain X.Y.Z base can be published)" "$N" "$wsv|X\\.Y\\.Z|plain" --nightly --ref $MAIN --date $D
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
# The existing modes still print exactly two lines (the nightly lines belong to --nightly alone).
R="$(fx_repo "$TMP" two 0.1.0 final)"
expect_ok "a tag run still prints exactly two lines" "$R" --tag v0.1.0 -- 0.1.0 false

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
