#!/usr/bin/env bash
# Fail on a bare `mktemp` (restact#946): with no template it makes /tmp/tmp.XXXXXXXXXX, which names no
# owner, so a leftover cannot be traced back to its script. Give it a named template under
# ${TMPDIR:-/tmp} (`mktemp -d "${TMPDIR:-/tmp}/<name>.XXXXXX"`) and remove it on exit (CLAUDE.md).
# Usage: scripts/check-mktemp.sh [FILE...]   (default: the tracked shell scripts, Makefiles and workflows)
set -u
cd "$(dirname "$0")/.." || exit 2
if [ $# -gt 0 ]; then files=("$@"); else
  # This check and its selftest name bare calls on purpose: the message and the fixtures.
  mapfile -t files < <(git ls-files -- '*.sh' 'Makefile' '*.mk' '.github/workflows/*.yml' ':!.claude' \
    ':!scripts/check-mktemp.sh' ':!scripts/check-mktemp-selftest.sh')
fi
[ ${#files[@]} -gt 0 ] || { echo "check-mktemp: no files to scan" >&2; exit 2; }
# A comment line is skipped. A call is bare when only flags follow `mktemp` before the command ends.
out="$(perl -ne 'next if /^\s*#/; print "$ARGV:$.: $_" if /(?<![\w-])mktemp(?:\s+-[A-Za-z]+)*\s*(?=$|[)`;|&])/; close ARGV if eof' "${files[@]}")" || exit 2
if [ -n "$out" ]; then
  printf '%s\n' "$out"
  echo "check-mktemp: bare mktemp; pass a template, e.g. mktemp -d \"\${TMPDIR:-/tmp}/<name>.XXXXXX\"" >&2
  exit 1
fi
echo "check-mktemp: clean"
