#!/usr/bin/env bash
# The release version guard (restact#485 T10, restact#523; design release.md 7.6).
#
#   preflight.sh --tag vX.Y.Z[-pre]          a tag run: the tag must be v + the workspace version
#   preflight.sh --dispatch-version X.Y.Z    a workflow_dispatch rehearsal: the input stands in for the tag
#   preflight.sh --nightly --ref REF [--skip-unchanged] [--date YYYYMMDD]
#                                            a nightly prerelease of the checked-out commit
#
# On success, and only then, prints two GITHUB_OUTPUT lines to stdout:
#   version=X.Y.Z[-pre]
#   prerelease=true|false
# A nightly prints four: version=X.Y.Z-nightly.D[.N] (from an X.Y.Z workspace) or X.Y.Z-rc.N.nightly.D[.N] (from an
# X.Y.Z-rc.N one), prerelease=true, tag=nightly-D[.N], skip=false. Any other workspace label is refused.
# Its tag is nightly-<date>, or nightly-<date>.N (N from 2) when a nightly for that date exists locally; only tags
# of exactly that shape count. A nightly keeps the lockstep check and, for REF refs/heads/main (the only ref that
# publishes), the ancestor-of-origin/main check; it skips the CHANGELOG check. With
# --skip-unchanged (which needs GH_TOKEN and GH_REPO, and is the only thing that calls gh), when the newest PUBLISHED
# nightly prerelease (a tag with no release, a draft or a non-prerelease never counts) already points at HEAD, prints
# only `skip=true` and exits 0. A gh failure exits 1; a published tag missing from the checkout builds, with a note.
# On failure exits 1 with `preflight: <reason>` on stderr and nothing on stdout. Usage errors exit 2.
# Checks: the version is well formed; bump-version.sh --check passes; make check-notices passes (the committed third-party notices are current); the CHANGELOG has a non-empty
# section; the checked-out commit is an ancestor of origin/main. A TAG run is strict: the version equals
# the workspace version, and the section is `## [X.Y.Z]` for a final, `## [Unreleased]` for a candidate.
# A TAG run also guards the restact-client plugin pins (plugins/restact-client/mcp/restact-pins.env). They name a
# published release, so they land in a commit after that release's tag; empty pins in a later release would ship a
# bootstrap that builds unpinned HEAD. So once any other v* tag exists in the checkout (an rc counts, nightly-* does
# not), the pins must name one of those tags, carry its commit (not the annotated tag object) as the rev, and hold
# three 64-hex digests; the first v* tag must carry empty pins. The bootstrap sources the file, so the guard refuses
# a NUL or CR byte, a repeated name, a line that is not NAME="value", any other line than blanks and comments, and a
# tag that is not a plain v-name (bash would expand $ or a backtick); the file itself is read as data, never sourced. The fix is `plugins/tools/update-restact-pins.sh <earlier tag>`, committed before tagging.
# A DISPATCH run is a rehearsal: only the semver shape is checked (no workspace match), and the notes
# come from `## [X.Y.Z]` when that is non-empty and else from `## [Unreleased]`. It only reads; it
# never edits the tree.
# The tree is the one this script lives in (<root>/scripts/release/).
set -u
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

die() { printf 'preflight: %s\n' "$*" >&2; exit 1; }
usage() {
  printf 'usage: preflight.sh --tag vX.Y.Z[-pre]\n       preflight.sh --dispatch-version X.Y.Z[-pre]\n       preflight.sh --nightly --ref REF [--skip-unchanged] [--date YYYYMMDD]\n' >&2
  exit 2
}

MODE="" ARG="" REF="" SKIP_UNCHANGED="" NDATE="" DATE_SET=""
while [ $# -gt 0 ]; do
  case "$1" in
    --nightly)
      [ -z "$MODE" ] || usage
      MODE="$1"; shift ;;
    --ref)
      [ $# -ge 2 ] && [ -z "$REF" ] || usage
      REF="$2"; shift 2 ;;
    --date)
      [ $# -ge 2 ] && [ -z "$DATE_SET" ] || usage
      NDATE="$2"; DATE_SET=1; shift 2 ;;
    --skip-unchanged) SKIP_UNCHANGED=1; shift ;;
    --tag|--dispatch-version)
      [ -z "$MODE" ] || usage
      [ $# -ge 2 ] || usage
      MODE="$1"; ARG="$2"; shift 2 ;;
    *) usage ;;
  esac
done
[ -n "$MODE" ] || usage
if [ "$MODE" = --nightly ]; then
  [ -n "$REF" ] || usage
  if [ -z "$DATE_SET" ]; then NDATE="$(date -u +%Y%m%d)"; fi
  [[ "$NDATE" =~ ^[0-9]{8}$ ]] || usage
elif [ -n "$REF$SKIP_UNCHANGED$DATE_SET" ]; then
  usage
fi

# The committed third-party notices must match the release inputs (offline; `make notices-verify` regenerates them in the runners job).
notices_check() {
  NOTICES_OUT="$(make -s -C "$ROOT" check-notices 2>&1)" || die "make check-notices failed (run make notices and commit release/notices): $(printf '%s' "$NOTICES_OUT" | tr '\n' ' ')"
}

NUM='(0|[1-9][0-9]*)'
PREID='(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)'
VER_RE="^${NUM}\\.${NUM}\\.${NUM}(-${PREID}(\\.${PREID})*)?\$"

if [ "$MODE" = --nightly ]; then
  WS="$(sed -n '/^\[workspace\.package\]/,/^\[/{s/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*$/\1/p;}' "$ROOT/Cargo.toml" | head -n 1)"
  [ -n "$WS" ] || die "cannot read the workspace version from Cargo.toml"
  [[ "$WS" =~ ^${NUM}\.${NUM}\.${NUM}(-rc\.${NUM})?$ ]] || die "a nightly needs an X.Y.Z or X.Y.Z-rc.N workspace version (got $WS)"
  # After an rc label the join is a dot: "-nightly" would make the rc number alphanumeric, which sorts after rc.N+1.
  case "$WS" in *-rc.*) JOIN=. ;; *) JOIN=- ;; esac
  CHECK_OUT="$("$ROOT/scripts/release/bump-version.sh" --check 2>&1)" || die "bump-version.sh --check failed: $(printf '%s' "$CHECK_OUT" | tr '\n' ' ')"
  notices_check
  if [ "$REF" = refs/heads/main ]; then
    git -C "$ROOT" rev-parse --verify -q origin/main >/dev/null || die "origin/main is not fetched; cannot check that the commit is on main"
    git -C "$ROOT" merge-base --is-ancestor HEAD origin/main || die "the commit is not an ancestor of origin/main"
  else
    printf 'preflight: %s is not main: built, never published\n' "$REF" >&2
  fi
  # Existing nightly tags as "date N tag" lines; a bare nightly-D counts as N=1. Other tag names are ignored.
  TAGS="$(git -C "$ROOT" tag -l 'nightly-*' | while IFS= read -r t; do
    if [[ "$t" =~ ^nightly-([0-9]{8})(\.([1-9][0-9]*))?$ ]]; then printf '%s %s %s\n' "${BASH_REMATCH[1]}" "${BASH_REMATCH[3]:-1}" "$t"; fi
  done)"
  if [ -n "$SKIP_UNCHANGED" ]; then
    [ -n "${GH_TOKEN:-}" ] || die "--skip-unchanged needs GH_TOKEN in the environment"
    [ -n "${GH_REPO:-}" ] || die "--skip-unchanged needs GH_REPO in the environment"
    # Only a published nightly prerelease counts: a tag left by a failed publish must not hide a build.
    PUB="$(gh release list --limit 1000 --json tagName,isPrerelease,isDraft --jq '.[] | select(.isPrerelease and (.isDraft | not)) | .tagName' 2>&1)" \
      || die "cannot list the releases: $(printf '%s' "$PUB" | tr '\n' ' ')"
    PUBKEYED="$(printf '%s\n' "$PUB" | while IFS= read -r t; do
      if [[ "$t" =~ ^nightly-([0-9]{8})(\.([1-9][0-9]*))?$ ]]; then printf '%s %s %s\n' "${BASH_REMATCH[1]}" "${BASH_REMATCH[3]:-1}" "$t"; fi
    done)"
    if [ -n "$PUBKEYED" ]; then
      NEWEST="$(printf '%s\n' "$PUBKEYED" | sort -k1,1 -k2,2n | tail -n 1 | cut -d' ' -f3)"
      HEAD_SHA="$(git -C "$ROOT" rev-parse --verify -q HEAD)" || die "cannot resolve HEAD"
      if NEWEST_SHA="$(git -C "$ROOT" rev-parse --verify -q "refs/tags/$NEWEST^{commit}")"; then
        if [ "$NEWEST_SHA" = "$HEAD_SHA" ]; then
          printf 'preflight: %s already points at HEAD: nothing to build\n' "$NEWEST" >&2
          printf 'skip=true\n'
          exit 0
        fi
      else
        printf 'preflight: the tag %s is not in this checkout: building\n' "$NEWEST" >&2
      fi
    fi
  fi
  MAXN="$(printf '%s\n' "$TAGS" | awk -v d="$NDATE" '$1 == d && $2 > m { m = $2 } END { print m + 0 }')"
  if [ "$MAXN" -eq 0 ]; then NTAG="nightly-$NDATE"; else NTAG="nightly-$NDATE.$((MAXN + 1))"; fi
  printf 'version=%s%snightly.%s\nprerelease=true\ntag=%s\nskip=false\n' "$WS" "$JOIN" "${NTAG#nightly-}" "$NTAG"
  exit 0
fi

if [ "$MODE" = --tag ]; then
  case "$ARG" in v*) VERSION="${ARG#v}" ;; *) die "the tag must start with v (got a tag without the v prefix)" ;; esac
  WHAT="tag"
else
  VERSION="$ARG"
  WHAT="dispatch version"
fi
# bash's =~ treats a newline as ordinary text, and $ would match before a trailing one only in other
# engines; reject any control character first so nothing can reach stdout or a message unvetted.
case "$VERSION" in *[![:print:]]*) die "the $WHAT is not a version" ;; esac
[[ "$VERSION" =~ $VER_RE ]] || die "the $WHAT is not a valid version (want X.Y.Z or X.Y.Z-pre, no v prefix for a dispatch input)"
# A tag publishes: push-images.sh pushes only X.Y.Z and X.Y.Z-rc.N, so refuse any other prerelease now, not after the build.
if [ "$MODE" = --tag ]; then
  case "$VERSION" in
    *-*) [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+-rc\.(0|[1-9][0-9]*)$ ]] || die "the tag's prerelease must be -rc.N (got $VERSION): only X.Y.Z and X.Y.Z-rc.N are published" ;;
  esac
fi

WS="$(sed -n '/^\[workspace\.package\]/,/^\[/{s/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*$/\1/p;}' "$ROOT/Cargo.toml" | head -n 1)"
[ -n "$WS" ] || die "cannot read the workspace version from Cargo.toml"
if [ "$MODE" = --tag ]; then
  [ "$VERSION" = "$WS" ] || die "the $WHAT $VERSION does not match the workspace version $WS"
else
  # build-target.sh stamps only the crate version or an unstamped *-dev label; refuse anything else before any build.
  case "$VERSION" in "$WS"|*-dev) ;; *) die "the $WHAT $VERSION is neither the workspace version $WS nor an X.Y.Z-dev label" ;; esac
fi

CHECK_OUT="$("$ROOT/scripts/release/bump-version.sh" --check 2>&1)" || die "bump-version.sh --check failed: $(printf '%s' "$CHECK_OUT" | tr '\n' ' ')"
notices_check

case "$VERSION" in *-*) PRE=true; SECTION="Unreleased" ;; *) PRE=false; SECTION="$VERSION" ;; esac
section_body() { # NAME -> the text under `## [NAME]` in CHANGELOG.md (empty when absent)
  awk -v want="## [$1]" '
    /^## \[/ { if (on) exit; if (index($0, want) == 1 && (length($0) == length(want) || substr($0, length(want) + 1, 1) ~ /[ \t]/)) on = 1; next }
    on { print }
  ' "$ROOT/CHANGELOG.md" 2>/dev/null
}
if [ "$MODE" = --dispatch-version ]; then
  BODY="$(section_body "$VERSION")"
  printf '%s' "$BODY" | grep -q '[^[:space:]]' || { SECTION="Unreleased"; BODY="$(section_body Unreleased)"; }
else
  BODY="$(section_body "$SECTION")"
fi
printf '%s' "$BODY" | grep -q '[^[:space:]]' || die "CHANGELOG.md has no non-empty [$SECTION] section"

git -C "$ROOT" rev-parse --verify -q origin/main >/dev/null || die "origin/main is not fetched; cannot check that the commit is on main"
git -C "$ROOT" merge-base --is-ancestor HEAD origin/main || die "the tagged commit is not an ancestor of origin/main"

if [ "$MODE" = --tag ]; then
  # An empty list is the first release. The tag being released is never "earlier", even when it already exists.
  OTHERS="$(git -C "$ROOT" tag -l 'v*' | grep -vxF -- "$ARG")"
  PINS="$ROOT/plugins/restact-client/mcp/restact-pins.env"
  FIX="run plugins/tools/update-restact-pins.sh <earlier tag> and commit before tagging"
  PIN_NAMES="RESTACT_MCP_RELEASE_TAG RESTACT_MCP_RELEASE_REV SHA256_X86_64_UNKNOWN_LINUX_GNU SHA256_AARCH64_UNKNOWN_LINUX_GNU SHA256_AARCH64_APPLE_DARWIN"
  if [ ! -f "$PINS" ]; then
    [ -z "$OTHERS" ] || die "the plugin pins file plugins/restact-client/mcp/restact-pins.env is missing; $FIX"
  else
    # The bootstrap sources this file: the last assignment wins and a CR or trailing bytes join the value. Accept only
    # the shape that source and this parse read the same way: each name once, as NAME="value", plus blanks and comments.
    # NUL hides lines from grep, and only space and tab are blanks to bash ([[:space:]] also takes VT and FF).
    [ "$(wc -c <"$PINS")" = "$(tr -d '\000' <"$PINS" | wc -c)" ] || die "the plugin pins file holds a NUL byte; $FIX"
    ! grep -aq "$(printf '\r')" "$PINS" || die "the plugin pins file holds a carriage return; $FIX"
    for V in $PIN_NAMES; do
      N="$(grep -acE "^[[:blank:]]*(export[[:blank:]]+)?$V\+?=" "$PINS")"
      [ "$N" = 1 ] || die "the plugin pins $V must appear on exactly one line (found $N); $FIX"
      grep -aqE "^$V=\"[^\"]*\"([[:blank:]]+#.*)?\$" "$PINS" || die "the plugin pins $V is malformed (want $V=\"value\"); $FIX"
    done
    BADLINE="$(grep -anvE "^[[:blank:]]*(#.*)?\$|^($(printf '%s' "$PIN_NAMES" | tr ' ' '|'))=\"[^\"]*\"([[:blank:]]+#.*)?\$" "$PINS" | head -n 1 | cut -d: -f1)"
    [ -z "$BADLINE" ] || die "the plugin pins file has an unexpected line $BADLINE (only the five assignments, blanks and comments)"
    pin() { sed -n "s/^$1=\"\([^\"]*\)\".*\$/\1/p" "$PINS"; } # NAME -> its quoted value; the file is never sourced
    PTAG="$(pin RESTACT_MCP_RELEASE_TAG)"
    PREV="$(pin RESTACT_MCP_RELEASE_REV)"
    if [ -z "$OTHERS" ]; then
      # The first release: the pins cannot name an earlier tag, so filled values are a mistake.
      ALLV=""; for V in $PIN_NAMES; do ALLV="$ALLV$(pin "$V")"; done
      [ -z "$ALLV" ] || die "the plugin pins are filled but no other v* tag exists to name; empty them before the first release"
    else
      [ -n "$PTAG" ] || die "the plugin pins are empty but an earlier release exists ($(printf '%s' "$OTHERS" | tr '\n' ' ')); $FIX"
      [[ "$PTAG" =~ ^v[0-9A-Za-z.+-]+$ ]] || die "the plugin pins tag is not a plain v* tag name (v, then letters, digits, . + -); $FIX"
      printf '%s\n' "$OTHERS" | grep -qxF -- "$PTAG" \
        || die "the plugin pins name tag '$PTAG', which is not an earlier v* tag in this checkout (the tag being released, $ARG, never counts); $FIX"
      PCOMMIT="$(git -C "$ROOT" rev-parse --verify -q "refs/tags/$PTAG^{commit}")" || die "cannot resolve the plugin pins tag $PTAG to a commit"
      [[ "$PREV" =~ ^[0-9a-f]{40}$ ]] || die "the plugin pins rev is not 40 lowercase hex; $FIX"
      [ "$PREV" = "$PCOMMIT" ] || die "the plugin pins rev does not match the commit of tag $PTAG (want $PCOMMIT, the commit, not the annotated tag object); $FIX"
      for V in SHA256_X86_64_UNKNOWN_LINUX_GNU SHA256_AARCH64_UNKNOWN_LINUX_GNU SHA256_AARCH64_APPLE_DARWIN; do
        [[ "$(pin "$V")" =~ ^[0-9a-f]{64}$ ]] || die "the plugin pins $V is not 64 lowercase hex; $FIX"
      done
    fi
  fi
fi

printf 'version=%s\nprerelease=%s\n' "$VERSION" "$PRE"
