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

printf '\n%d passed, %d failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
