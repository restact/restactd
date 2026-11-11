#!/usr/bin/env bash
# The release version guard (restact#485 T10, restact#523; design release.md 7.6).
#
#   preflight.sh --tag vX.Y.Z[-pre]          a tag run: the tag must be v + the workspace version
#   preflight.sh --dispatch-version X.Y.Z    a workflow_dispatch rehearsal: the input stands in for the tag
#
# On success, and only then, prints two GITHUB_OUTPUT lines to stdout:
#   version=X.Y.Z[-pre]
#   prerelease=true|false
# On failure exits 1 with `preflight: <reason>` on stderr and nothing on stdout. Usage errors exit 2.
# Checks: the version is well formed; a tag run also passes check-release-gate.sh --tag; bump-version.sh --check passes; the CHANGELOG has a non-empty
# section; the checked-out commit is an ancestor of origin/main. A TAG run is strict: the version equals
# the workspace version, and the section is `## [X.Y.Z]` for a final, `## [Unreleased]` for a candidate.
# A DISPATCH run is a rehearsal: only the semver shape is checked (no workspace match), and the notes
# come from `## [X.Y.Z]` when that is non-empty and else from `## [Unreleased]`. It only reads; it
# never edits the tree.
# The tree is the one this script lives in (<root>/scripts/release/).
set -u
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

die() { printf 'preflight: %s\n' "$*" >&2; exit 1; }
usage() {
  printf 'usage: preflight.sh --tag vX.Y.Z[-pre]\n       preflight.sh --dispatch-version X.Y.Z[-pre]\n' >&2
  exit 2
}

MODE="" ARG=""
while [ $# -gt 0 ]; do
  case "$1" in
    --tag|--dispatch-version)
      [ -z "$MODE" ] || usage
      [ $# -ge 2 ] || usage
      MODE="$1"; ARG="$2"; shift 2 ;;
    *) usage ;;
  esac
done
[ -n "$MODE" ] || usage

NUM='(0|[1-9][0-9]*)'
PREID='(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)'
VER_RE="^${NUM}\\.${NUM}\\.${NUM}(-${PREID}(\\.${PREID})*)?\$"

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

# A tag also holds what only a release may not ship: WIT for a feature the host refuses to run (ADR-0161 D2).
if [ "$MODE" = --tag ]; then
  GATE_OUT="$("$ROOT/scripts/check-release-gate.sh" --tag 2>&1)" || die "the release gate check failed: $(printf '%s' "$GATE_OUT" | tr '\n' ' ')"
fi

git -C "$ROOT" rev-parse --verify -q origin/main >/dev/null || die "origin/main is not fetched; cannot check that the commit is on main"
git -C "$ROOT" merge-base --is-ancestor HEAD origin/main || die "the tagged commit is not an ancestor of origin/main"

printf 'version=%s\nprerelease=%s\n' "$VERSION" "$PRE"
