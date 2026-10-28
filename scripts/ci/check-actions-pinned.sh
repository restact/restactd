#!/usr/bin/env bash
# Guard: every third-party `uses:` in the workflows and composite actions is pinned to a full
# 40-hex commit SHA followed by a `# vX.Y.Z` comment (Dependabot's github-actions ecosystem
# updates SHA pins and keeps the comment). `docker://` refs need an @sha256: digest. Local `./`
# paths are exempt. Every parsed `uses` (PyYAML, any depth) must also sit on a block-form line. Usage: check-actions-pinned.sh [ROOT]. Exit 1, with file:line per violation.
set -u
here="$(cd "$(dirname "$0")" && pwd)"
root="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
shopt -s nullglob
files=("$root"/.github/workflows/*.yml "$root"/.github/workflows/*.yaml \
       "$root"/.github/actions/*/action.yml "$root"/.github/actions/*/action.yaml)
python3 -E -c "import sys; sys.path.pop(0); import yaml" 2>/dev/null || { echo "check-actions-pinned: PyYAML is required (python3 -m pip install -r scripts/ci/requirements.txt)" >&2; exit 2; }
if ! python3 -E "$here/check_actions_pinned.py" "$root/" "${files[@]}"; then
  echo "check-actions-pinned: pin each third-party action to a 40-hex commit SHA with a '# vX.Y.Z' comment." >&2
  exit 1
fi
echo "check-actions-pinned: ok"
