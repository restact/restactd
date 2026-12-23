#!/usr/bin/env bash
# Guard: every third-party `uses:` in the workflows and composite actions is pinned to a full
# 40-hex commit SHA followed by a `# vX.Y.Z` comment (Dependabot's github-actions ecosystem
# updates SHA pins and keeps the comment). `docker://` refs need an @sha256: digest. Local `./` paths need no
# pin themselves, but the action file they point at (and the local actions that one uses) is scanned; a local
# path that escapes ROOT or has no action file (and is not a workflow file) is refused. Every parsed `uses`
# (PyYAML, any depth) must also sit on a block-form line. Needs Python 3.11+ and PyYAML (user site included).
# Usage: check-actions-pinned.sh [ROOT]. Exit 1, with file:line per violation.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
root="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
shopt -s nullglob
files=("$root"/.github/workflows/*.yml "$root"/.github/workflows/*.yaml)
# Composite actions at any depth; the helper also follows every local `uses: ./path` to its action file.
while IFS= read -r f; do files+=("$f"); done < <(find "$root/.github/actions" -type f \( -name action.yml -o -name action.yaml \) 2>/dev/null | LC_ALL=C sort)
python3 -E -P -c "pass" 2>/dev/null || { echo "check-actions-pinned: Python 3.11 or newer is required (python3 -P)" >&2; exit 2; }
python3 -E -P -c "import yaml" 2>/dev/null || { echo "check-actions-pinned: PyYAML is required (see the header of scripts/ci/requirements.txt for the install commands)" >&2; exit 2; }
if ! python3 -E -P "$here/check_actions_pinned.py" "$root/" "${files[@]}"; then
  echo "check-actions-pinned: pin each third-party action to a 40-hex commit SHA with a '# vX.Y.Z' comment." >&2
  exit 1
fi
echo "check-actions-pinned: ok"
