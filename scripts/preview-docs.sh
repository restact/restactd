#!/usr/bin/env bash
set -euo pipefail

if (( $# )); then
  if [[ $# == 1 && ( $1 == --help || $1 == -h ) ]]; then
    echo "Usage: scripts/preview-docs.sh"
    echo "Preview the docs locally with C4 diagrams exported by LikeC4."
    echo "Set DOCS_SITE_PORT (9191) or DOCS_BASE (/restactd) to change the URL."
    exit 0
  fi
  echo "Unexpected arguments. Run scripts/preview-docs.sh --help for usage." >&2
  exit 2
fi

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
base=${DOCS_BASE-/restactd}
base=${base#/}
printf 'Starting docs preview at http://127.0.0.1:%s/%s (Ctrl-C to stop)\n' "${DOCS_SITE_PORT:-9191}" "${base:+${base%/}/}"
exec make docs-site-dev C4_EXPORT=run
