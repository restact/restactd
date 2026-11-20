#!/usr/bin/env bash
# Fail when a black-box suite names a fixed path under /tmp or ${TMPDIR:-/tmp}: two runs of one suite on a
# machine then share (and truncate) each other's logs and capture files. Every per-run file belongs inside one
# `mktemp -d` directory the suite owns; a line that calls mktemp (a template) is the allowed way to make one.
# Usage: scripts/ci/check-suite-run-dirs.sh [FILE...]   (default: every black-box suite)
set -u
cd "$(dirname "$0")/../.." || exit 2
if [ $# -gt 0 ]; then files=("$@"); else
  mapfile -t files < <(git ls-files -- 'scripts/*-test.sh' 'scripts/spike-smoke.sh' 'scripts/conformance-test.sh' \
    'cli/scripts/mcp/m*.sh')
fi
[ ${#files[@]} -gt 0 ] || { echo "check-suite-run-dirs: no files to scan" >&2; exit 2; }
# Skipped: comment lines, and the template argument of a mktemp call (the allowed way to make a directory); a fixed path
# elsewhere on the same line is still flagged. Flagged after that: any TMPDIR reference (a temp root held in a variable
# or a default form) and any /tmp that no word character follows, so a literal path, a bare "/tmp" or BASE=/tmp.
out="$(perl -ne 'next if /^\s*#/; (my $l = $_) =~ s/(?<![\w-])mktemp\b(?:\s+-\S+)*\s+(?:"[^"]*"|\x27[^\x27]*\x27|\S+)//g; print "$ARGV:$.: $_" if $l =~ m#\bTMPDIR\b|(?<![\w.\$}~-])/tmp(?![\w.-])#; close ARGV if eof' "${files[@]}")" || exit 2
if [ -n "$out" ]; then
  printf '%s\n' "$out"
  echo "check-suite-run-dirs: fixed temp path; keep per-run files in one run directory from mktemp -d \"\${TMPDIR:-/tmp}/<suite>.XXXXXX\"" >&2
  exit 1
fi
echo "check-suite-run-dirs: clean"
