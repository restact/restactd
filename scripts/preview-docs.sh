#!/usr/bin/env bash
set -euo pipefail

if (( $# )); then
  if [[ $# == 1 && ( $1 == --help || $1 == -h ) ]]; then
    echo "Usage: scripts/preview-docs.sh"
    echo "Preview the docs locally with C4 diagrams exported by Docker."
    echo "Set DOCS_SITE_PORT (9191) or DOCS_BASE (/restactd) to change the URL."
    exit 0
  fi
  echo "Unexpected arguments. Run scripts/preview-docs.sh --help for usage." >&2
  exit 2
fi

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
if ! command -v docker >/dev/null; then
  echo "The diagrams need Docker. Install the Docker CLI and put it on PATH." >&2
  exit 1
fi
if ! docker info >/dev/null; then
  echo "Check that the Docker daemon is running and you have access to its socket." >&2
  exit 1
fi

base=${DOCS_BASE-/restactd}
base=${base#/}
printf 'Starting docs preview at http://127.0.0.1:%s/%s (Ctrl-C to stop)\n' "${DOCS_SITE_PORT:-9191}" "${base:+${base%/}/}"
exec make docs-site-dev C4_EXPORT=run
