#!/usr/bin/env bash
# Guard: every third-party `uses:` in the workflows and composite actions is pinned to a full
# 40-hex commit SHA followed by a `# vX.Y.Z` comment (Dependabot's github-actions ecosystem
# updates SHA pins and keeps the comment). `docker://` refs need an @sha256: digest. Local `./`
# paths are exempt. Usage: check-actions-pinned.sh [ROOT]. Exit 1, with file:line per violation.
set -u
root="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
shopt -s nullglob
files=("$root"/.github/workflows/*.yml "$root"/.github/workflows/*.yaml \
       "$root"/.github/actions/*/action.yml "$root"/.github/actions/*/action.yaml)
bad=0
for f in "${files[@]}"; do
  rel="${f#"$root"/}"
  while IFS= read -r hit; do
    n="${hit%%:*}"; line="${hit#*:}"
    # take the FIRST `uses:` on the line; a later one in a comment or string is not the use
    [[ $line =~ (^|[[:space:]{,-])uses:[[:space:]]*(.*)$ ]]
    pre="${line%%uses:*}"
    case "$pre" in
      *"{"*) echo "$rel:$n: flow-mapping uses: is refused, write the block form: ${line#"${line%%[![:space:]]*}"}"; bad=1; continue ;;
    esac
    ref="${BASH_REMATCH[2]}"; ref="${ref#[\"\']}"
    case "$ref" in
      ./*|../*) continue ;;
      docker://*)
        # the digest must be part of the ref itself, not of a trailing comment
        printf '%s' "${ref%%#*}" | grep -qE '@sha256:[0-9a-f]{64}([[:space:]]|$)' && continue ;;
      *)
        printf '%s' "$ref" | grep -qE '^[^@[:space:]]+@[0-9a-f]{40}[[:space:]]+#[[:space:]]*v?[0-9]' && continue ;;
    esac
    echo "$rel:$n: $ref"; bad=1
  done < <(grep -nE '(^|[[:space:]{,-])uses:' "$f" | grep -vE '^[0-9]+:[[:space:]]*#')
done
if [ "$bad" -ne 0 ]; then
  echo "check-actions-pinned: pin each third-party action to a 40-hex commit SHA with a '# vX.Y.Z' comment." >&2
  exit 1
fi
echo "check-actions-pinned: ok"
