#!/usr/bin/env bash
# Guard: no workflow or composite action fetches from a distro mirror at run time (apt, apk, playwright install-deps). A mirror
# outage then cannot fail a job; tools come pinned from a registry, a release asset or an image.
# One install is allowed: the line directly under the marker comment below (clang for the ASan leg, until the runner image ships it).
# Usage: check-no-apt.sh [ROOT]. Exit 1 with `file:line` per hit.
set -u
root="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
dirs=("$root/.github/workflows")
[ -d "$root/.github/workflows" ] || { echo "check-no-apt: $root/.github/workflows does not exist; wrong root?" >&2; exit 2; }
[ -d "$root/.github/actions" ] && dirs+=("$root/.github/actions")
pkg='(^|[^[:alnum:]_.-])(apt(-get)?[[:space:]]+([^|;&#]*[[:space:]])?(install|update|upgrade|dist-upgrade|full-upgrade|build-dep)|apk[[:space:]]+add)\b'
pw='playwright[[:space:]]+([^|;&#]*[[:space:]])?install-deps|--with-deps|cache-apt-pkgs-action'
marker='# installed here until the runner image ships clang'
hits="$(grep -rnE "$pkg|$pw" "${dirs[@]}" 2>/dev/null | grep -vE '^[^:]+:[0-9]+:[[:space:]]*#' | while IFS= read -r hit; do
  f="${hit%%:*}"; rest="${hit#*:}"; n="${rest%%:*}"
  prev="$(sed -n "$((n-1))p" "$f" | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')"
  [ "$prev" = "$marker" ] || printf '%s\n' "$hit"
done)"
if [ -n "$hits" ]; then
  printf '%s\n' "$hits" >&2
  echo "check-no-apt: a workflow step installs from the distro mirrors at run time; pin the tool from a registry or image instead" >&2
  exit 1
fi
echo "check-no-apt: ok"
