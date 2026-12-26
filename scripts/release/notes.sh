#!/usr/bin/env bash
# shellcheck disable=SC2016  # backticks in printf formats are Markdown, not expansions
# The GitHub Release body writer (restact#485 T10; design release.md 7.4).
#
#   notes.sh --tag vX.Y.Z[-pre] --runner-sums FILE --wasm-runner-sums FILE [--image-slim sha256:HEX --image-full sha256:HEX]
#            [--repo OWNER/REPO]                                   (default restact/restactd)
#            [--no-images]           nothing was pushed: omit the image section and the image verify lines
#            [--dispatch]            a workflow_dispatch rehearsal: `## [X.Y.Z]` when non-empty, else `## [Unreleased]`
#
# Writes the Release body (Markdown) to stdout: the CHANGELOG section of the tree this script lives in
# (`## [X.Y.Z]` for a final tag, `## [Unreleased]` for a candidate), the download names, the
# compatibility baseline (spec revision from release/protocol-revision, WIT package and digest from wit/), the
# verification lines, the full runner hashes (--runner-sums is the js/py runners' SHA256SUMS,
# --wasm-runner-sums the WebAssembly pair's, whose own sha256 is the single pin for the pair) and, when given, the
# image digests. Every input is validated before it is spliced into the text. Failure: exit 1 with
# `notes: <reason>` on stderr and nothing on stdout; usage errors exit 2.
set -u
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

die() { printf 'notes: %s\n' "$*" >&2; exit 1; }
usage() {
  printf 'usage: notes.sh --tag vX.Y.Z[-pre] --runner-sums FILE --wasm-runner-sums FILE [--image-slim DIGEST --image-full DIGEST] [--repo OWNER/REPO] [--dispatch] [--no-images]\n' >&2
  exit 2
}

TAG="" SUMS="" WSUMS="" SLIM="" FULL="" REPO="restact/restactd" HAVE_SLIM=0 HAVE_FULL=0 DISPATCH=0 NO_IMAGES=0
while [ $# -gt 0 ]; do
  if [ "$1" = --dispatch ]; then DISPATCH=1; shift; continue; fi
  if [ "$1" = --no-images ]; then NO_IMAGES=1; shift; continue; fi
  [ $# -ge 2 ] || usage
  case "$1" in
    --tag) TAG="$2" ;;
    --runner-sums) SUMS="$2" ;;
    --wasm-runner-sums) WSUMS="$2" ;;
    --image-slim) SLIM="$2"; HAVE_SLIM=1 ;;
    --image-full) FULL="$2"; HAVE_FULL=1 ;;
    --repo) REPO="$2" ;;
    *) usage ;;
  esac
  shift 2
done
[ -n "$TAG" ] && [ -n "$SUMS" ] && [ -n "$WSUMS" ] || usage
if [ "$NO_IMAGES" = 1 ]; then SLIM="" FULL="" HAVE_SLIM=0 HAVE_FULL=0; fi

NUM='(0|[1-9][0-9]*)'
PREID='(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)'
VER_RE="^${NUM}\\.${NUM}\\.${NUM}(-${PREID}(\\.${PREID})*)?\$"
case "$TAG" in *[![:print:]]*) die "the tag is not a version tag" ;; esac
case "$TAG" in v*) VERSION="${TAG#v}" ;; *) die "the tag must be v + a version" ;; esac
[[ "$VERSION" =~ $VER_RE ]] || die "the tag is not a valid version tag"

[[ "$REPO" =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]] || die "the repo must be OWNER/REPO"

if [ "$HAVE_SLIM" != "$HAVE_FULL" ]; then die "give both image digests or neither (--image-slim and --image-full)"; fi
DIGEST_RE='^sha256:[0-9a-f]{64}$'
if [ "$HAVE_SLIM" = 1 ]; then
  [[ "$SLIM" =~ $DIGEST_RE ]] || die "the slim image digest is not sha256:<64 hex>"
  [[ "$FULL" =~ $DIGEST_RE ]] || die "the full image digest is not sha256:<64 hex>"
fi

[ -f "$SUMS" ] || die "the runner sums file $SUMS does not exist"
runner_hash() { # NAME -> the 64-hex hash, or fail
  local h
  h="$(awk -v n="$1" '$2 == n || $2 == "*" n { print $1; exit }' "$SUMS")"
  [[ "$h" =~ ^[0-9a-f]{64}$ ]] || return 1
  printf '%s' "$h"
}
JS="$(runner_hash js_runner.wasm)" || die "no valid sha256 for js_runner.wasm in the runner sums file"
PY="$(runner_hash py_runner.wasm)" || die "no valid sha256 for py_runner.wasm in the runner sums file"
[ -f "$WSUMS" ] || die "the wasm runner sums file $WSUMS does not exist"
wasm_hash() { # NAME -> the 64-hex hash from the wasm runner sums, or fail
  local h
  h="$(awk -v n="$1" '$2 == n || $2 == "*" n { print $1; exit }' "$WSUMS")"
  [[ "$h" =~ ^[0-9a-f]{64}$ ]] || return 1
  printf '%s' "$h"
}
WC="$(wasm_hash wasm_compiler.wasm)" || die "no valid sha256 for wasm_compiler.wasm in the wasm runner sums file"
WR="$(wasm_hash wasm_runner.wasm)" || die "no valid sha256 for wasm_runner.wasm in the wasm runner sums file"
if command -v sha256sum >/dev/null 2>&1; then WPIN="$(sha256sum "$WSUMS")"; else WPIN="$(shasum -a 256 "$WSUMS")"; fi
WPIN="${WPIN%% *}"

case "$VERSION" in *-*) PRE=1; SECTION="Unreleased" ;; *) PRE=0; SECTION="$VERSION" ;; esac
section_body() { # NAME -> the text under `## [NAME]` in CHANGELOG.md (empty when absent)
  awk -v want="## [$1]" '
    /^## \[/ { if (on) exit; if (index($0, want) == 1 && (length($0) == length(want) || substr($0, length(want) + 1, 1) ~ /[ \t]/)) on = 1; next }
    on { print }
  ' "$ROOT/CHANGELOG.md" 2>/dev/null
}
BODY="$(section_body "$SECTION")"
if [ "$DISPATCH" = 1 ]; then
  BODY="$(section_body "$VERSION")"
  printf '%s' "$BODY" | grep -q '[^[:space:]]' || { SECTION="Unreleased"; BODY="$(section_body Unreleased)"; }
fi
printf '%s' "$BODY" | grep -q '[^[:space:]]' || die "CHANGELOG.md has no non-empty [$SECTION] section"

# GitHub refuses a Release body over 125,000 characters. The fixed parts below take about 6,000, so past BODY_MAX the longest
# section is replaced by a link to the changelog at the tag.
BODY_MAX=115000
if [ "${#BODY}" -gt "$BODY_MAX" ]; then
  BODY="$(printf '%s\n' "$BODY" | awk -v url="https://github.com/$REPO/blob/$TAG/CHANGELOG.md" '
    /^### / { n++ }
    { line[NR] = $0; sec[NR] = n + 0; if (n) size[n] += length($0) + 1 }
    END {
      for (i = 1; i <= n; i++) if (size[i] > size[big]) big = i
      for (i = 1; i <= NR; i++) {
        if (!big || sec[i] != big) print line[i]
        else if (line[i] ~ /^### /) printf "%s\n\nThis section is too long for this page. Read it in [CHANGELOG.md](%s).\n\n", line[i], url
      }
    }')"
  [ "${#BODY}" -le "$BODY_MAX" ] || die "the [$SECTION] section of CHANGELOG.md is too long for a GitHub Release, even without its longest part"
fi

# The compatibility baseline: what this release was built and checked against. Every input is committed in the tree.
REV_FILE="$ROOT/release/protocol-revision"
[ -f "$REV_FILE" ] || die "release/protocol-revision does not exist"
[ "$(awk 'END { print NR }' "$REV_FILE")" = 1 ] || die "release/protocol-revision must be exactly one line"
PROTO_REV="$(head -n 1 "$REV_FILE")"
[[ "$PROTO_REV" =~ ^[0-9a-f]{40}$ ]] || die "release/protocol-revision is not a 40-character lowercase hex commit"
WIT_PKG="$(awk '/^package [^ ]+;[ \t]*$/ { sub(/^package /, ""); sub(/;[ \t]*$/, ""); print; exit }' "$ROOT/wit/world.wit" 2>/dev/null)"
[[ "$WIT_PKG" =~ ^[a-z][a-z0-9-]*:[a-z][a-z0-9-]*@${NUM}\.${NUM}\.${NUM}$ ]] || die "wit/world.wit has no package line of the form namespace:name@X.Y.Z;"
# The digest is the sha256 of the `sha256sum *.wit` listing, in C-locale name order, so two releases that share it ship the same package.
[ -z "$(find "$ROOT/wit" -mindepth 2 -name '*.wit' -print -quit)" ] || die "wit/ has a .wit file below the top level, which the digest does not cover"
if command -v sha256sum >/dev/null 2>&1; then SHA=(sha256sum); else SHA=(shasum -a 256); fi
# C collation for the glob: byte order, whatever the caller's locale.
WIT_LISTING="$(cd "$ROOT/wit" && export LC_ALL=C && "${SHA[@]}" -- *.wit 2>/dev/null)" && [ -n "$WIT_LISTING" ] || die "the WIT digest could not be computed over wit/*.wit"
WIT_DIGEST="$(printf '%s\n' "$WIT_LISTING" | "${SHA[@]}")"
WIT_DIGEST="${WIT_DIGEST%% *}"
[[ "$WIT_DIGEST" =~ ^[0-9a-f]{64}$ ]] || die "the WIT digest is not a sha256 hex string"
if [ "$PRE" = 1 ]; then WIT_STATUS="not frozen; it may still change before the final release."; else WIT_STATUS="frozen."; fi

TARGETS="x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin"
{
  if [ "$PRE" = 1 ]; then
    printf 'This is a release candidate (a prerelease), not a stable release.\n\n'
  fi
  printf '%s\n\n' "$BODY" | sed -e '/./,$!d'
  printf '## Downloads\n\n'
  printf 'Each archive unpacks to `<name>-<version>-<target>/` with `bin/`, `share/`, `LICENSE` and `THIRD-PARTY-LICENSES.txt` (the licences of the bundled third-party components).\n\n'
  printf '| Archive | Contents |\n|---|---|\n'
  for t in $TARGETS; do
    printf '| `restactd-%s-%s.tar.gz` | the host, without PostgreSQL |\n' "$TAG" "$t"
  done
  for t in $TARGETS; do
    printf '| `restactd-full-%s-%s.tar.gz` | the host with PostgreSQL, OpenBao and OpenTelemetry |\n' "$TAG" "$t"
  done
  for t in $TARGETS; do
    printf '| `restact-%s-%s.tar.gz` | the `restact` client and its MCP bridge |\n' "$TAG" "$t"
  done
  for t in $TARGETS; do
    printf '| `restact-conformance-%s-%s.tar.gz` | the conformance runner |\n' "$TAG" "$t"
  done
  printf '| `restactd-runners-%s.tar.gz` | the JavaScript, Python and WebAssembly runner components, with `LICENSE` and `THIRD-PARTY-LICENSES.txt` |\n' "$TAG"
  printf '| `restactd-docs-%s.tar.gz` | the documentation site as static files, for restact.org/docs |\n' "$TAG"
  for p in restactd restactd-full restact restact-conformance; do
    printf '| `%s-%s.cdx.json` | the CycloneDX SBOM of the `%s` archives |\n' "$p" "$TAG" "$p"
  done
  for p in js-runner py-runner wasm-runner; do
    printf '| `%s-%s.cdx.json` | the CycloneDX SBOM of the %s component |\n' "$p" "$TAG" "$p"
  done
  printf '| `checksums.txt` | SHA-256 of every file above |\n\n'
  if [ "$HAVE_SLIM" = 1 ]; then
    printf 'Only the `restactd-full` archives and the `-full` image carry PostgreSQL support.\n\n'
  else
    printf 'Only the `restactd-full` archives carry PostgreSQL support.\n\n'
  fi
  printf '## Compatibility baseline\n\n'
  printf -- '- Protocol revision: restact/restact@%s\n' "$PROTO_REV"
  printf -- '- WIT package: %s\n' "$WIT_PKG"
  printf -- '- WIT digest: sha256:%s\n' "$WIT_DIGEST"
  printf -- '- Conformance: restact-conformance %s\n' "$VERSION"
  printf -- '- WIT status: %s\n\n' "$WIT_STATUS"
  printf '## Verify\n\n```sh\nsha256sum -c checksums.txt --ignore-missing\n'
  printf 'gh attestation verify <archive> --repo %s --deny-self-hosted-runners\n' "$REPO"
  if [ "$HAVE_SLIM" = 1 ]; then
    printf 'gh attestation verify oci://ghcr.io/restact/restactd:%s --repo %s --deny-self-hosted-runners\n' "$VERSION" "$REPO"
    printf 'gh attestation verify oci://ghcr.io/restact/restactd:%s-full --repo %s --deny-self-hosted-runners\n' "$VERSION" "$REPO"
  fi
  printf '```\n\n'
  printf 'Each SBOM is attested to what it describes: a `restactd`, `restactd-full`, `restact` or `restact-conformance` archive, or a runner component'"'"'s `.wasm` file from the runners tarball. The runners and docs tarballs have none. For example:\n\n'
  printf '```sh\ngh attestation verify restactd-%s-x86_64-unknown-linux-gnu.tar.gz --repo %s --deny-self-hosted-runners --predicate-type https://cyclonedx.org/bom\n' "$TAG" "$REPO"
  if [ "$HAVE_SLIM" = 1 ]; then
    for sfx in "" -full; do
      printf 'gh attestation verify oci://ghcr.io/restact/restactd:%s%s --repo %s --deny-self-hosted-runners --predicate-type https://cyclonedx.org/bom\n' "$VERSION" "$sfx" "$REPO"
    done
  fi
  printf '```\n\n'
  printf '## Runner hashes\n\n```\n%s  js_runner.wasm\n%s  py_runner.wasm\n%s  wasm_compiler.wasm\n%s  wasm_runner.wasm\n```\n\n' "$JS" "$PY" "$WC" "$WR"
  printf 'The WebAssembly runner pair is pinned by the sha256 of its `SHA256SUMS`:\n\n```\n%s\n```\n\n' "$WPIN"
  if [ "$HAVE_SLIM" = 1 ]; then
    printf '## Images\n\n'
    printf -- '- `ghcr.io/restact/restactd:%s` (%s)\n' "$VERSION" "$SLIM"
    printf -- '- `ghcr.io/restact/restactd:%s-full` (%s)\n\n' "$VERSION" "$FULL"
    if [ "$PRE" = 0 ]; then
      MM="${VERSION%.*}"
      printf 'A final release is also published as `:%s`, `:latest`, `:%s-full` and `:full`.\n\n' "$MM" "$MM"
    fi
  fi
  printf '## macOS\n\n'
  printf 'The macOS binaries are unsigned and not notarized. If you downloaded the archives with a browser, clear the quarantine flag on the unpacked directories, or Gatekeeper refuses to open the binaries:\n\n'
  printf '```sh\nxattr -dr com.apple.quarantine restact*-v%s-aarch64-apple-darwin\n```\n' "$VERSION"
} 
