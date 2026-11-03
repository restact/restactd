#!/usr/bin/env bash
# Guard: the text `make help` prints says what each target does, with no issue references
# (#123, restact#123) and no names of the project's own CI runners (ARC, arc-light).
#
#   check-make-help.sh [MAKEFILE]
#
# Reads the `target: ## text` and `##@ Section` lines the help target prints. With no argument
# it first checks itself against planted fixtures, then checks the repository's Makefile.
# Exit 0 clean, 1 on a finding.
set -euo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# help_text FILE: one "target: text" line per help entry, as `make help` lists them.
help_text() {
  awk '/^[a-zA-Z0-9_-]+:.*##/ { t = $0; sub(/:.*/, "", t); s = $0; sub(/^[^#]*##[ ]*/, "", s); print t ": " s }
       /^##@/ { print substr($0, 5) }' "$1"
}
bad_lines() {
  help_text "$1" | grep -E '#[0-9]+|\bARC\b|\barc-[a-z]+' || true
}

if [ $# -eq 0 ]; then
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/check-make-help.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  printf 'a: ## Build the host\n' > "$tmp/clean"
  for planted in 'a: ## Build the host (restact#12)' 'a: ## Build the host (#881)' \
                 'a: ## Runs on arc-light' 'a: ## Lands on an ARC runner' '##@ Setup (restactd#9)'; do
    printf '%s\n' "$planted" > "$tmp/planted"
    if [ -z "$(bad_lines "$tmp/planted")" ]; then
      echo "check-make-help: self-test: '$planted' was not caught" >&2; exit 1
    fi
  done
  if [ -n "$(bad_lines "$tmp/clean")" ]; then
    echo "check-make-help: self-test: a clean line was flagged" >&2; exit 1
  fi
  set -- Makefile
fi

found=$(bad_lines "$1")
if [ -n "$found" ]; then
  echo "check-make-help: help text in $1 names an issue or an internal runner; say what the target does instead:" >&2
  printf '%s\n' "$found" | sed 's/^/  /' >&2
  exit 1
fi
echo "check-make-help: $(help_text "$1" | wc -l | tr -d ' ') help lines clean"
