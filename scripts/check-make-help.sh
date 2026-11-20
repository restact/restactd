#!/usr/bin/env bash
# Guard: the text `make help` prints says what each target does, with no issue references
# (#123, restact#123), plan task ids (T4:) or names of the project's own CI runners (ARC, arc-light).
#
#   check-make-help.sh [MAKEFILE]
#
# Reads the `target: ## text` and `##@ Section` lines the help target prints. With no argument
# it first checks itself against planted fixtures, then checks the repository's Makefile.
# Exit 0 clean, 1 on a finding, 2 when the file is unreadable or has no help lines.
set -euo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# help_text FILE: one "target: text" line per help entry, as `make help` lists them.
help_text() {
  awk '/^[a-zA-Z0-9_-]+:.*##/ { t = $0; sub(/:.*/, "", t); s = $0; sub(/^[^#]*##[ ]*/, "", s); print t ": " s }
       /^##@/ { print substr($0, 5) }' "$1"
}
bad_lines() {
  help_text "$1" | grep -E '#[0-9]+|(^|[^[:alnum:]_])(ARC([^[:alnum:]_]|$)|arc-[a-z]+|T[0-9]+:)' || true
}

if [ $# -eq 0 ]; then
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/check-make-help.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  printf 'a: ## Build the host\n' > "$tmp/clean"
  for planted in 'a: ## Build the host (restact#12)' 'a: ## Build the host (#881)' \
                 'a: ## Runs on arc-light' 'a: ## Lands on an ARC runner' '##@ Setup (restactd#9)' \
                 'a: ## T4: package the crates'; do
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

if [ ! -r "$1" ]; then echo "check-make-help: cannot read $1" >&2; exit 2; fi
if [ -z "$(help_text "$1")" ]; then echo "check-make-help: $1 has no help lines" >&2; exit 2; fi
found=$(bad_lines "$1")
if [ -n "$found" ]; then
  echo "check-make-help: help text in $1 names an issue, a plan task id or an internal runner; say what the target does instead:" >&2
  printf '%s\n' "$found" | sed 's/^/  /' >&2
  exit 1
fi
echo "check-make-help: $(help_text "$1" | wc -l | tr -d ' ') help lines clean"
