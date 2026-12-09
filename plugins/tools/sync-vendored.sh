#!/usr/bin/env bash
# sync-vendored.sh — re-copy canonical files into the plugin skill trees per
# tools/vendored.manifest.
#
#   ./plugins/tools/sync-vendored.sh
#
# `make plugins-check` runs the sync and fails if `git diff` shows drift. The hand-distilled
# cheat-sheets are guarded separately by tools/check-sources-reviewed.sh.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
MANIFEST="$REPO_ROOT/plugins/tools/vendored.manifest"

sync_manifest() {
  local line src dest transform
  while IFS= read -r line; do
    case "$line" in ''|\#*) continue ;; esac
    src="${line%% -> *}"
    dest="${line#* -> }"
    transform=""
    case "$dest" in
      *' !'*)
        transform="${dest##*' !'}"
        dest="${dest%% !*}"
        ;;
    esac
    if [ ! -f "$REPO_ROOT/$src" ]; then
      echo "sync-vendored: missing source: $src" >&2
      return 1
    fi
    mkdir -p "$(dirname "$REPO_ROOT/$dest")"
    cp "$REPO_ROOT/$src" "$REPO_ROOT/$dest"
    case "$transform" in
      '') ;;
      fix-schema-path)
        # check_discovery.py finds its schema next to itself inside references/.
        sed 's/parents\[1\]/parents[0]/' "$REPO_ROOT/$dest" >"$REPO_ROOT/$dest.tmp"
        mv "$REPO_ROOT/$dest.tmp" "$REPO_ROOT/$dest"
        ;;
      *)
        echo "sync-vendored: unknown transform '!$transform' for $dest" >&2
        return 1
        ;;
    esac
    case "$dest" in *.sh) chmod +x "$REPO_ROOT/$dest" ;; esac
    echo "  synced $dest"
  done <"$MANIFEST"
}

case "${1:-}" in
  '')
    sync_manifest
    ;;
  *)
    echo "usage: sync-vendored.sh" >&2
    exit 2
    ;;
esac
