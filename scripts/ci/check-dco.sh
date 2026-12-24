#!/usr/bin/env bash
# DCO sign-off check (restactd#896): every non-merge commit in BASE..HEAD must carry a
# Signed-off-by trailer whose name and email match the commit's author (case-insensitive, trimmed).
#
#   check-dco.sh BASE HEAD
#
# Trailers are read with git's trailer parser, so a quoted body line does not count. Merge commits
# are exempt. Dependabot is the one exception: an author of exactly
# `dependabot[bot] <49699333+dependabot[bot]@users.noreply.github.com>` passes with the sign-off
# `dependabot[bot] <support@github.com>` that GitHub adds. Exit 0 when every commit passes, 1 listing
# each offender (short sha and subject) with the fix, 2 on a usage error or an unresolvable ref.
set -euo pipefail
if [ $# -ne 2 ]; then
  echo "usage: check-dco.sh BASE HEAD" >&2
  exit 2
fi
base="$1"; head="$2"
for ref in "$base" "$head"; do
  git rev-parse --verify --quiet "$ref^{commit}" >/dev/null || { echo "check-dco: cannot resolve '$ref'" >&2; exit 2; }
done

norm() { printf '%s' "$1" | tr '[:upper:]' '[:lower:]' | sed -E 's/^[[:space:]]+//; s/[[:space:]]+$//'; }

db_author="dependabot[bot] <49699333+dependabot[bot]@users.noreply.github.com>"
db_signoff="dependabot[bot] <support@github.com>"

# Fail closed: a rev-list failure aborts here (set -e), never reads as an empty range.
commits=$(git rev-list --no-merges "$base..$head")

total=0; bad=0
while IFS= read -r sha; do
  [ -n "$sha" ] || continue
  total=$((total + 1))
  author=$(norm "$(git log -1 --format='%an <%ae>' "$sha")")
  ok=0
  while IFS= read -r line; do
    line=$(norm "$line")
    [ -n "$line" ] || continue
    if [ "$line" = "$author" ]; then ok=1; break; fi
    if [ "$author" = "$(norm "$db_author")" ] && [ "$line" = "$(norm "$db_signoff")" ]; then ok=1; break; fi
  done < <(git log -1 --format='%(trailers:key=Signed-off-by,valueonly,unfold)' "$sha")
  if [ "$ok" = 0 ]; then
    [ "$bad" = 0 ] && echo "check-dco: commits without a Signed-off-by matching their author:" >&2
    bad=$((bad + 1))
    # Printable ASCII only, and no "##" left to start a ##[command]: the runner reads workflow
    # commands from the log, and a subject is the PR author's text.
    subj=$(git log -1 --format='%s' "$sha" | LC_ALL=C tr -cd '[:print:]' | sed -E ':a; s/##/# #/; ta')
    echo "  $(git log -1 --format='%h' "$sha") $subj" >&2
  fi
done <<<"$commits"

if [ "$bad" -gt 0 ]; then
  echo "check-dco: $bad of $total commit(s) unsigned. Fix with: git rebase --signoff \$(git merge-base HEAD upstream/main) and force-push (see CONTRIBUTING.md, Licence and sign-off)" >&2
  exit 1
fi
echo "check-dco: all $total commit(s) in $base..$head are signed off"
