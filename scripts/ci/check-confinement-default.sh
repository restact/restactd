#!/usr/bin/env bash
# Fail when a script, the Makefile or a workflow boots a host under RESTACT_ISOLATION=process without applying the
# RESTACT_WORKER_CONFINEMENT rule (macOS has no Landlock; ADR-0177). A script passes by sourcing lib/test-host.sh, or by
# sourcing lib/confinement-default.sh AND calling confinement_apply or confinement_value. Anything else needs a reasoned
# entry in confinement-default.allow; a Makefile or workflow cannot source, so every hit there is an entry.
# Usage: check-confinement-default.sh [--allow FILE] [FILE...]   (default: every tracked script, the Makefile, workflows)
#        check-confinement-default.sh --list   (print the default file list, for the selftest)
set -u
cd "$(dirname "$0")/../.." || exit 2
allow=scripts/ci/confinement-default.allow
if [ "${1:-}" = --allow ]; then [ $# -ge 2 ] || exit 2; allow="$2"; shift 2; fi
default_scan=""
list=""; if [ "${1:-}" = --list ]; then list=1; shift; fi
if [ $# -gt 0 ]; then files=("$@"); else
  default_scan=1
  mapfile -t files < <(git ls-files -- 'scripts/*.sh' 'cli/scripts/*.sh' Makefile '.github/workflows/*.yml' '.github/actions/*.yml' ':!scripts/ci/testdata')
fi
if [ -n "$list" ]; then printf '%s\n' "${files[@]}"; exit 0; fi
[ ${#files[@]} -gt 0 ] || { echo "check-confinement-default: no files to scan" >&2; exit 2; }
[ -f "$allow" ] || { echo "check-confinement-default: allowlist $allow not found" >&2; exit 2; }

# Quoted and variable values count: the guard cannot know what $iso holds.
sets_re='^[^#]*RESTACT_ISOLATION=["'\'']?(process|\$)'
src_host_re='^[[:space:]]*(\.|source)[[:space:]].*(^|[/"'\'' ])lib/test-host\.sh'
src_rule_re='^[[:space:]]*(\.|source)[[:space:]].*[/"'\'' ]confinement-default\.sh'
call_re='^[^#]*\bconfinement_(apply|value)\b'

allowed=()
while IFS= read -r line; do
  case "$line" in ''|'#'*) continue ;; esac
  path="${line%%[[:space:]]*}"
  reason="${line#*#}"
  if [ "$reason" = "$line" ] || [ -z "${reason//[[:space:]]/}" ]; then
    echo "check-confinement-default: allowlist entry $path has no reason (\`path  # reason\`)" >&2; exit 1
  fi
  allowed+=("$path")
done <"$allow"
is_allowed() { local a; for a in "${allowed[@]+"${allowed[@]}"}"; do [ "$a" = "$1" ] && return 0; done; return 1; }

rc=0
for f in "${files[@]}"; do
  hit="$(grep -nE "$sets_re" "$f" | head -1)"
  [ -n "$hit" ] || continue
  grep -qE "$src_host_re" "$f" && continue
  grep -qE "$src_rule_re" "$f" && grep -qE "$call_re" "$f" && continue
  is_allowed "$f" && continue
  echo "$f:${hit%%:*}: boots under process isolation without applying the RESTACT_WORKER_CONFINEMENT rule"
  rc=1
done
# An entry must name a file that still boots under isolation, so the list cannot rot (a default scan checks every entry; an
# explicit file list only the entries it names).
for a in "${allowed[@]+"${allowed[@]}"}"; do
  check=""
  [ -n "$default_scan" ] && check=1
  for f in "${files[@]}"; do [ "$f" = "$a" ] && check=1; done
  [ -n "$check" ] || continue
  if ! { [ -f "$a" ] && grep -qE "$sets_re" "$a"; }; then
    echo "check-confinement-default: stale allowlist entry $a (the file is gone or no longer boots under process isolation)"; rc=1
  fi
done
if [ "$rc" -ne 0 ]; then
  echo "check-confinement-default: source lib/test-host.sh, or lib/confinement-default.sh and call confinement_apply/confinement_value, or allowlist the file with a reason" >&2
  exit 1
fi
echo "check-confinement-default: clean"
