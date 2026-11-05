#!/usr/bin/env bash
# Guard: no retired name reappears in the tracked tree. Covers the rebrand sets (slash-form
# protocol name, old host crate, old repo slug, in-repo spec paths, old bridge name), the old
# bridge name in a tracked path or tracked content, and the retired MCP bridge binary name in a
# shell or JSON file (the bridge is the `restact mcp` subcommand).
#
#   check-old-name.sh [FILE...]
#
# With no argument it checks every tracked file. With paths it checks only the tracked files under
# them (in the index git sees), with the same rules and exclusions, so a self-test can plant a
# fixture and check it alone instead of re-reading the whole tree. `make check-old-name` runs this
# with no argument, plus the rebrand tool's own unit self-test.
# Exit 0 clean, 1 on a finding, 2 when a path given is not tracked or git cannot list or search
# the tree; a failing rebrand pass exits with the rebrand tool's own status.
set -uo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)" || exit 2

# A path given that git does not track fails here, rather than passing with nothing checked.
if [ $# -gt 0 ]; then
  files=$(git ls-files --error-unmatch -- "$@") || exit 2
fi

python3 scripts/rebrand/rebrand.py --set prose --set crate --set specpaths --set bridge --check -- "$@" || exit $?

# The two names are split so this file does not match itself.
old_bridge='verbs''mith'
old_bin='restact''-mcp'

# Pathspecs: the files given, or the whole tree.
if [ $# -gt 0 ]; then paths=("$@"); else paths=(.); fi

out=$(git ls-files -- "${paths[@]}") || exit 2
out=$(printf '%s\n' "$out" | grep -i -- "$old_bridge"; true)
if [ -n "$out" ]; then echo "$out" | sed 's/^/old bridge name in a tracked path: /'; exit 1; fi

out=$(git grep -Iil "$old_bridge" -- "${paths[@]}" ':!scripts/rebrand' ':!spec/decisions/*-mcp-bridge-rename*'; [ $? -le 1 ]) || exit 2
if [ -n "$out" ]; then echo "$out" | sed 's/^/old bridge name in tracked content: /'; exit 1; fi

# Shell and JSON files only. Pathspecs are ORed, so the tracked files under the paths given are
# narrowed to those two types here rather than intersected by git.
if [ $# -gt 0 ]; then
  typed=()
  while IFS= read -r f; do case "$f" in *.sh|*.json) typed+=("$f") ;; esac; done <<<"$files"
else
  typed=('*.sh' '*.json')
fi
if [ ${#typed[@]} -gt 0 ]; then
  out=$(git grep -nIP "$old_bin"'(?!:|-blackbox)' -- "${typed[@]}" ':!scripts/rebrand' ':!scripts/check-old-name-selftest.sh' ':!spec/decisions'; [ $? -le 1 ]) || exit 2
  out=$(printf '%s\n' "$out" | grep -v 'serverInfo'; true); out=$(printf '%s' "$out" | sed '/^$/d')
  if [ -n "$out" ]; then echo "$out" | sed "s/^/retired $old_bin binary name (use: restact mcp): /"; exit 1; fi
fi
exit 0
