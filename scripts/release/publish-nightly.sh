#!/usr/bin/env bash
# Publish a nightly prerelease and prune old ones.
#
#   publish-nightly.sh --tag nightly-D[.N] --version VERSION --sha SHA --assets DIR
#                      [--today YYYYMMDD] [--keep-days N]
#
# VERSION is X.Y.Z-nightly.D[.N] or X.Y.Z-rc.N.nightly.D[.N].
#
# Needs GH_TOKEN and GH_REPO in the environment, as gh does. --today defaults to today in UTC, --keep-days to 90.
# Everything is checked before the first write: the tag and version shapes (the version's suffix is the tag's), SHA as
# 40 lowercase hex, DIR as an exact asset set (asset-names.sh), and DIR's checksums.txt as byte-identical to what
# checksums.sh --x86-only derives for VERSION, so the upload is exactly that set. Then:
#   - the tag ref is asked of the API: absent (404) is created on SHA, at SHA is reused, at another commit or any
#     other API error fails (an error is never read as "absent");
#   - the release: absent is created, a draft (a failed earlier upload) is deleted and created again, a published
#     one fails (a nightly is immutable). It is created as a prerelease with --verify-tag, uploading exactly the
#     listed assets and checksums.txt from inside DIR, never a glob;
#   - after the create, releases are pruned: only published prereleases tagged nightly-D[.N] are candidates, the
#     newest candidate is always kept, and any other whose tag DATE is before today - keep-days is deleted with its tag.
# If the create fails, a tag this run made is removed when no release (not even a draft) exists for it; a reused
# tag is never removed, and nothing is pruned.
# Failure: exit 1, `publish-nightly: <reason>` on stderr. Usage errors exit 2.
set -u
export LC_ALL=C

HERE="$(cd "$(dirname "$0")" && pwd)"
die() { printf 'publish-nightly: %s\n' "$*" >&2; exit 1; }
usage() {
  printf 'usage: publish-nightly.sh --tag nightly-D[.N] --version X.Y.Z-nightly.D[.N]|X.Y.Z-rc.N.nightly.D[.N] --sha SHA --assets DIR [--today YYYYMMDD] [--keep-days N]\n' >&2
  exit 2
}

# Never read these from the environment (the workflow exports TAG, VERSION and SHA too): only the flags set them.
TAG="" VERSION="" SHA="" DIR="" TAG_SET="" VERSION_SET="" SHA_SET="" DIR_SET=""
TODAY="" KEEP=90 TODAY_SET="" KEEP_SET=""
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || usage
  case "$1" in
    --tag)       [ -z "$TAG_SET" ] || usage; TAG="$2"; TAG_SET=1 ;;
    --version)   [ -z "$VERSION_SET" ] || usage; VERSION="$2"; VERSION_SET=1 ;;
    --sha)       [ -z "$SHA_SET" ] || usage; SHA="$2"; SHA_SET=1 ;;
    --assets)    [ -z "$DIR_SET" ] || usage; DIR="$2"; DIR_SET=1 ;;
    --today)     [ -z "$TODAY_SET" ] || usage; TODAY="$2"; TODAY_SET=1 ;;
    --keep-days) [ -z "$KEEP_SET" ] || usage; KEEP="$2"; KEEP_SET=1 ;;
    *) usage ;;
  esac
  shift 2
done
[ -n "$TAG_SET" ] && [ -n "$VERSION_SET" ] && [ -n "$SHA_SET" ] && [ -n "$DIR_SET" ] || usage
if [ -z "$TODAY_SET" ]; then TODAY="$(date -u +%Y%m%d)"; fi
[[ "$TODAY" =~ ^[0-9]{8}$ ]] || usage
[[ "$KEEP" =~ ^[0-9]+$ ]] || usage

[ -n "${GH_TOKEN:-}" ] || die "GH_TOKEN is not set"
[ -n "${GH_REPO:-}" ] || die "GH_REPO is not set"

NUM='(0|[1-9][0-9]*)'
TAG_RE='^nightly-([0-9]{8})(\.([1-9][0-9]*))?$'
for v in "$TAG" "$VERSION" "$SHA"; do case "$v" in *[![:print:]]*) die "an argument holds a control character" ;; esac; done
[[ "$TAG" =~ $TAG_RE ]] || die "the tag is not nightly-YYYYMMDD[.N]"
SUFFIX="${TAG#nightly-}"
[[ "$VERSION" =~ ^${NUM}\.${NUM}\.${NUM}(-|-rc\.${NUM}\.)nightly\.(.+)$ ]] && [ "${BASH_REMATCH[6]}" = "$SUFFIX" ] \
  || die "the version is not X.Y.Z-nightly.$SUFFIX or X.Y.Z-rc.N.nightly.$SUFFIX (the tag's suffix)"
[[ "$SHA" =~ ^[0-9a-f]{40}$ ]] || die "the sha is not 40 lowercase hex"

# The prune cutoff is computed here so a window that cannot be computed fails before the first write.
CUTOFF="$(date -u -d "$TODAY - $KEEP days" +%Y%m%d 2>/dev/null)" && [[ "$CUTOFF" =~ ^[0-9]{8}$ ]] || die "cannot compute the prune cutoff from --today $TODAY and --keep-days $KEEP"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/publish-nightly.XXXXXX")" || die "cannot create a temporary directory"
trap 'rm -rf "$TMP"' EXIT

NAMES="$("$HERE/asset-names.sh" "$DIR" 2>"$TMP/err")" || die "the asset set is not valid: $(tr '\n' ' ' < "$TMP/err")"
mkdir "$TMP/derive" && cp -a "$DIR/." "$TMP/derive/" || die "cannot copy the assets for the checksums check"
"$HERE/checksums.sh" --x86-only "$TMP/derive" "$VERSION" >/dev/null 2>"$TMP/err" || die "the assets are not the x86-only set for $VERSION: $(tr '\n' ' ' < "$TMP/err")"
cmp -s "$TMP/derive/checksums.txt" "$DIR/checksums.txt" || die "checksums.txt differs from the one derived for $VERSION"
mapfile -t FILES <<< "$NAMES"

TAG_MADE=""
# The tag ref. gh prints "(HTTP 404)" for an absent ref; any other failure is an error, never "absent".
if REF_SHA="$(gh api "repos/$GH_REPO/git/ref/tags/$TAG" --jq .object.sha 2>"$TMP/err")"; then
  [ "$REF_SHA" = "$SHA" ] || die "the tag $TAG already points at $REF_SHA, not $SHA"
elif grep -q 'HTTP 404' "$TMP/err"; then
  gh api -X POST "repos/$GH_REPO/git/refs" -f "ref=refs/tags/$TAG" -f "sha=$SHA" >/dev/null || die "cannot create the tag $TAG"
  TAG_MADE=1
else
  die "cannot read the tag $TAG: $(tr '\n' ' ' < "$TMP/err")"
fi

# The release: only a draft or nothing may be replaced.
if DRAFT="$(gh release view "$TAG" --json isDraft --jq .isDraft 2>"$TMP/err")"; then
  [ "$DRAFT" = true ] || die "the release $TAG is published: a nightly is immutable"
  gh release delete "$TAG" --yes >/dev/null || die "cannot delete the draft release $TAG"
elif ! grep -q 'release not found' "$TMP/err"; then
  die "cannot read the release $TAG: $(tr '\n' ' ' < "$TMP/err")"
fi

cat > "$TMP/notes.md" <<NOTES
A nightly prerelease of main at commit $SHA. It is not a release: it carries no attestations and no images.

Verify the files you download with checksums.txt (sha256sum -c --ignore-missing checksums.txt).
Nightlies are deleted after $KEEP days; the newest is always kept.
NOTES
if ! (cd "$DIR" && gh release create "$TAG" --prerelease --verify-tag --title "$TAG" --notes-file "$TMP/notes.md" "${FILES[@]}" checksums.txt); then
  # A tag this run made and no release (not even a draft) to hold it would be an orphan: remove it so a re-run starts clean.
  if [ -n "$TAG_MADE" ] && gh release view "$TAG" --json isDraft --jq .isDraft 2>&1 | grep -q 'release not found'; then
    gh api -X DELETE "repos/$GH_REPO/git/refs/tags/$TAG" >/dev/null \
      || die "cannot create the release $TAG, and cannot remove the tag $TAG it created"
    die "cannot create the release $TAG (the tag it created was removed)"
  fi
  die "cannot create the release $TAG"
fi

# Prune. Candidates: published prereleases tagged exactly nightly-D[.N]. The newest is never deleted; the age is the tag's date.
CAND="$(gh release list --limit 1000 --json tagName,isPrerelease,isDraft --jq '.[] | select(.isPrerelease and (.isDraft | not)) | .tagName' 2>"$TMP/err")" \
  || die "cannot list the releases: $(tr '\n' ' ' < "$TMP/err")"
KEYED="$(printf '%s\n' "$CAND" | while IFS= read -r t; do
  if [[ "$t" =~ $TAG_RE ]]; then printf '%s %s %s\n' "${BASH_REMATCH[1]}" "${BASH_REMATCH[3]:-1}" "$t"; fi
done | sort -k1,1 -k2,2n)"
[ -n "$KEYED" ] || exit 0
NEWEST="$(printf '%s\n' "$KEYED" | tail -n 1 | cut -d' ' -f3)"
while read -r d _ t; do
  [ "$t" != "$NEWEST" ] || continue
  [[ "$d" < "$CUTOFF" ]] || continue
  gh release delete "$t" --yes --cleanup-tag >/dev/null || die "cannot delete the old release $t"
done <<< "$KEYED"
exit 0
