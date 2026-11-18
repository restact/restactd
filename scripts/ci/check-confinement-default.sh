#!/usr/bin/env bash
# Fail when a script under scripts/ or cli/scripts/ boots a host with RESTACT_ISOLATION=process but takes no
# RESTACT_WORKER_CONFINEMENT rule. Under isolation the host defaults to `required` and refuses to start without Landlock
# (macOS never has it), so such a script breaks there. Source scripts/lib/test-host.sh (the suites; it applies the rule) or
# scripts/lib/confinement-default.sh (a script that must stay pristine, such as the release smoke), or list the file in
# scripts/ci/confinement-default.allow with a reason.
# Usage: scripts/ci/check-confinement-default.sh [--allow FILE] [FILE...]   (default: every tracked script)
set -u
cd "$(dirname "$0")/../.." || exit 2
allow=scripts/ci/confinement-default.allow
if [ "${1:-}" = --allow ]; then [ $# -ge 2 ] || exit 2; allow="$2"; shift 2; fi
if [ $# -gt 0 ]; then files=("$@"); else
  mapfile -t files < <(git ls-files -- 'scripts/*.sh' 'cli/scripts/*.sh' ':!scripts/ci/testdata')
fi
[ ${#files[@]} -gt 0 ] || { echo "check-confinement-default: no files to scan" >&2; exit 2; }
[ -f "$allow" ] || { echo "check-confinement-default: allowlist $allow not found" >&2; exit 2; }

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

rc=0
for f in "${files[@]}"; do
  sets="$(grep -nE '^[^#]*RESTACT_ISOLATION=process' "$f" | head -1)"
  [ -n "$sets" ] || continue
  # A sourcing line (not a comment) naming the shared pieces; the mcp suites reach them through their own lib.sh.
  if grep -qE '^[[:space:]]*(\.|source)[[:space:]].*(test-host|confinement-default)\.sh' "$f"; then continue; fi
  case "$f" in cli/scripts/mcp/*) grep -qE '^[[:space:]]*(\.|source)[[:space:]].*lib\.sh' "$f" && continue ;; esac
  listed=""
  for a in "${allowed[@]+"${allowed[@]}"}"; do [ "$a" = "$f" ] && listed=1; done
  [ -n "$listed" ] && continue
  echo "$f:${sets%%:*}: boots under process isolation and takes no RESTACT_WORKER_CONFINEMENT rule"
  rc=1
done
# An allowlist entry must still name a script that sets it, so the list cannot rot.
for a in "${allowed[@]+"${allowed[@]}"}"; do
  [ $# -gt 0 ] && continue
  if ! { [ -f "$a" ] && grep -qE '^[^#]*RESTACT_ISOLATION=process' "$a"; }; then
    echo "check-confinement-default: stale allowlist entry $a (the file is gone or no longer boots under process isolation)"; rc=1
  fi
done
if [ "$rc" -ne 0 ]; then
  echo "check-confinement-default: source scripts/lib/test-host.sh or scripts/lib/confinement-default.sh, or allowlist the script with a reason" >&2
  exit 1
fi
echo "check-confinement-default: clean"
