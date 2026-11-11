#!/usr/bin/env bash
# Guard: no workflow or composite action fetches from a distro mirror at run time (apt, apt-get). A mirror
# outage then cannot fail a job; tools come pinned from a registry, a release asset or an image.
# Usage: check-no-apt.sh [ROOT]. Exit 1 with `file:line` per hit.
set -u
root="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
hits="$(grep -rnE '(^|[^[:alnum:]_.-])apt(-get)?[[:space:]]+([^|;&#]*[[:space:]])?(install|update|upgrade)\b' \
  "$root/.github/workflows" "$root/.github/actions" 2>/dev/null | grep -vE '^[^:]+:[0-9]+:[[:space:]]*#')"
if [ -n "$hits" ]; then
  printf '%s\n' "$hits" >&2
  echo "check-no-apt: a workflow step installs from the distro mirrors at run time; pin the tool from a registry or image instead" >&2
  exit 1
fi
echo "check-no-apt: ok"
