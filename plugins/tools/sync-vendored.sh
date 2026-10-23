#!/usr/bin/env bash
# sync-vendored.sh — re-copy canonical files into the plugin skill trees per
# tools/vendored.manifest, and (with --update-lock) bless the current canonical
# sources behind the HAND-DISTILLED cheat-sheets into tools/sources.lock.
#
#   ./plugins/tools/sync-vendored.sh                # sync the verbatim copies
#   ./plugins/tools/sync-vendored.sh --update-lock  # sync + refresh sources.lock
#
# `make plugins-check` runs the sync and fails if `git diff` shows drift, and
# fails if sources.lock no longer matches the canonical docs (meaning a doc
# changed and the distilled cheat-sheets need a review before re-blessing).
#
# sources.lock holds one stanza per source (`# <path>`, the sha256, a blank
# line), so two branches that re-bless different docs merge without a conflict
# while two that change the same doc still do.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
MANIFEST="$REPO_ROOT/plugins/tools/vendored.manifest"
LOCK="$REPO_ROOT/plugins/tools/sources.lock"

# Canonical sources the hand-distilled reference docs are derived from. A hash
# mismatch vs sources.lock means "the canonical doc changed — re-review the
# distillations, then run --update-lock". Keep in sync with the cheat-sheets:
#   docs/http-api.md            -> restact-http-basics, restact-data-plane,
#                                  restact-schedules-events, restact-publish-verbs
#   docs/authoring-verbs.md     -> restact-publish-verbs, restact-rust-verb-sdk
#   docs/configuration.md       -> restact-auth-tokens, restact-host-config-deploy
#   docs/building-applications.md -> restact-embed-host
#   conformance/README.md       -> restact-conformance-validation
#   sdk/README.md               -> restact-rust-verb-sdk
#   docker-compose.postgres.yml -> restact-host-config-deploy
DISTILLED_SOURCES=(
  docs/http-api.md
  docs/authoring-verbs.md
  docs/configuration.md
  docs/building-applications.md
  conformance/README.md
  sdk/README.md
  docker-compose.postgres.yml
)

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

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

# render_lock prints the lock for the current tree: one "# path / hash / blank"
# stanza per source. The unchanged header and blank lines keep updates to
# different sources from merging as conflicts.
render_lock() {
  local f
  for f in "${DISTILLED_SOURCES[@]}"; do
    if [ ! -f "$REPO_ROOT/$f" ]; then
      echo "sync-vendored: missing distilled source: $f" >&2
      return 1
    fi
    printf '# %s\n%s\n\n' "$f" "$(sha256 "$REPO_ROOT/$f")"
  done
}

update_lock() {
  if ! render_lock >"$LOCK.tmp"; then
    rm -f "$LOCK.tmp"
    return 1
  fi
  mv "$LOCK.tmp" "$LOCK"
  echo "  wrote $(basename "$LOCK") (${#DISTILLED_SOURCES[@]} sources)"
}

check_lock() {
  # Verify sources.lock against the working tree; list every stale entry.
  local ok=0 line want="" path="" have
  if [ ! -f "$LOCK" ]; then
    echo "sync-vendored: $LOCK missing — run: ./plugins/tools/sync-vendored.sh --update-lock" >&2
    return 1
  fi
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    case "$line" in
      "# "*) path="${line#\# }"; continue ;;
    esac
    want="$line"
    [ -n "$path" ] || continue
    if [ ! -f "$REPO_ROOT/$path" ]; then
      echo "  STALE  $path (file missing)" >&2
      ok=1
      continue
    fi
    have="$(sha256 "$REPO_ROOT/$path")"
    if [ "$have" != "$want" ]; then
      echo "  STALE  $path changed since the distilled cheat-sheets were last reviewed" >&2
      ok=1
    fi
  done <"$LOCK"
  if [ "$ok" -ne 0 ]; then
    echo "sync-vendored: canonical docs changed — review the derived references/ cheat-sheets" >&2
    echo "  (see the mapping at the top of plugins/tools/sync-vendored.sh), then re-bless with:" >&2
    echo "  ./plugins/tools/sync-vendored.sh --update-lock" >&2
    return 1
  fi
  # Hashes are current; the file must also be byte-for-byte the current format.
  if ! cmp -s <(render_lock) "$LOCK"; then
    echo "sync-vendored: sources.lock is not in the current format; run --update-lock after reviewing" >&2
    echo "  (expected lock vs the committed one; review the docs named here):" >&2
    diff <(render_lock) "$LOCK" >&2
    return 1
  fi
  echo "  sources.lock is current"
}

case "${1:-}" in
  --update-lock)
    sync_manifest
    update_lock
    ;;
  --check-lock)
    check_lock
    ;;
  '')
    sync_manifest
    ;;
  *)
    echo "usage: sync-vendored.sh [--update-lock|--check-lock]" >&2
    exit 2
    ;;
esac
