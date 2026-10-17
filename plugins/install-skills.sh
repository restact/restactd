#!/usr/bin/env bash
# install-skills.sh — install the REST:ACT agent skills for Codex CLI / Cursor
# (or any tool that loads the Agent Skills standard from `.agents/skills/`).
# Claude Code users don't need this: use the plugin marketplace instead
# (`/plugin marketplace add <this repo>` → `/plugin install restact-client@restact`).
#
#   install-skills.sh [options]
#     --plugin <p>     restact-client | restact-builder | all   (default: all)
#     --project <dir>  install into <dir>/.agents/skills        (default: $PWD)
#     --global         install into ~/.agents/skills instead
#     --mode <m>       copy | symlink                           (default: copy;
#                      symlink keeps a repo checkout live-editable)
#     --check          report install status (up-to-date / outdated /
#                      locally-modified / not-installed); exit 1 if any outdated
#     --force          overwrite a locally-modified installed skill
#     --uninstall      remove the selected plugins' skills + lock entries
#
# A plugin's skills always install AS A SET (they reference each other by
# sibling-relative paths). State is tracked in <target>/skills-lock.json;
# entries for skills from other sources are preserved.
set -euo pipefail

PLUGINS_ROOT="$(cd "$(dirname "$0")" && pwd)"

PLUGIN="all"
TARGET_BASE="$PWD"
GLOBAL=""
MODE="copy"
ACTION="install"
FORCE=""

usage() { grep '^#   ' "$0" | sed 's/^#   //' >&2; exit 2; }

while [ $# -gt 0 ]; do
  case "$1" in
    --plugin) PLUGIN="${2:?--plugin needs a value}"; shift ;;
    --project) TARGET_BASE="${2:?--project needs a dir}"; shift ;;
    --global) GLOBAL=1 ;;
    --mode) MODE="${2:?--mode needs copy|symlink}"; shift ;;
    --check) ACTION="check" ;;
    --uninstall) ACTION="uninstall" ;;
    --force) FORCE=1 ;;
    -h|--help) usage ;;
    *) echo "unknown option: $1" >&2; usage ;;
  esac
  shift
done

case "$MODE" in copy|symlink) ;; *) echo "error: --mode must be copy or symlink" >&2; exit 2 ;; esac
case "$PLUGIN" in
  all) PLUGINS=(restact-client restact-builder) ;;
  restact-client|restact-builder) PLUGINS=("$PLUGIN") ;;
  *) echo "error: unknown plugin '$PLUGIN' (restact-client | restact-builder | all)" >&2; exit 2 ;;
esac

if [ -n "$GLOBAL" ]; then
  TARGET="$HOME/.agents/skills"
else
  TARGET="${TARGET_BASE%/}/.agents/skills"
fi
LOCK="$TARGET/skills-lock.json"

sha_stream() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum | awk '{print $1}'
  else shasum -a 256 | awk '{print $1}'; fi
}

dir_hash() {
  # Content hash of a skill dir: hash of the sorted (file-hash, path) listing.
  local d="$1" f
  (
    cd "$d"
    find . -type f ! -name '.DS_Store' | LC_ALL=C sort | while IFS= read -r f; do
      printf '%s  %s\n' "$(sha_stream <"$f")" "$f"
    done
  ) | sha_stream
}

lock_get() {
  # lock_get <skill> -> stored computedHash (empty if absent / no python3)
  command -v python3 >/dev/null 2>&1 || return 0
  [ -f "$LOCK" ] || return 0
  python3 - "$LOCK" "$1" <<'PY'
import json, sys
try:
    data = json.load(open(sys.argv[1]))
except Exception:
    sys.exit(0)
entry = data.get("skills", {}).get(sys.argv[2])
if entry:
    print(entry.get("computedHash", ""))
PY
}

lock_set() {
  # lock_set <skill> <plugin> <version> <mode> <hash>
  command -v python3 >/dev/null 2>&1 || { echo "warn: python3 not found — $LOCK not updated" >&2; return 0; }
  python3 - "$LOCK" "$1" "$2" "$3" "$4" "$5" <<'PY'
import json, os, sys
path, skill, plugin, version, mode, digest = sys.argv[1:7]
data = {"version": 1, "skills": {}}
if os.path.exists(path):
    try:
        data = json.load(open(path))
    except Exception:
        pass
data.setdefault("skills", {})[skill] = {
    "source": f"restactd/plugins/{plugin}/skills/{skill}",
    "sourceType": "restact-repo",
    "plugin": plugin,
    "version": version,
    "mode": mode,
    "computedHash": digest,
}
with open(path, "w") as fh:
    json.dump(data, fh, indent=2, sort_keys=True)
    fh.write("\n")
PY
}

lock_del() {
  command -v python3 >/dev/null 2>&1 || return 0
  [ -f "$LOCK" ] || return 0
  python3 - "$LOCK" "$1" <<'PY'
import json, sys
path, skill = sys.argv[1:3]
try:
    data = json.load(open(path))
except Exception:
    sys.exit(0)
data.get("skills", {}).pop(skill, None)
with open(path, "w") as fh:
    json.dump(data, fh, indent=2, sort_keys=True)
    fh.write("\n")
PY
}

plugin_version() {
  local pj="$PLUGINS_ROOT/$1/.claude-plugin/plugin.json"
  if command -v python3 >/dev/null 2>&1 && [ -f "$pj" ]; then
    python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("version",""))' "$pj"
  fi
}

RC=0
for plugin in "${PLUGINS[@]}"; do
  version="$(plugin_version "$plugin")"
  for src in "$PLUGINS_ROOT/$plugin/skills"/*/; do
    [ -d "$src" ] || continue
    skill="$(basename "$src")"
    dest="$TARGET/$skill"

    case "$ACTION" in
      check)
        if [ ! -e "$dest" ]; then
          printf '%-32s not-installed\n' "$skill"
          continue
        fi
        if [ -L "$dest" ]; then
          printf '%-32s up-to-date (symlink)\n' "$skill"
          continue
        fi
        src_hash="$(dir_hash "$src")"
        inst_hash="$(dir_hash "$dest")"
        lock_hash="$(lock_get "$skill")"
        if [ -n "$lock_hash" ] && [ "$inst_hash" != "$lock_hash" ]; then
          printf '%-32s locally-modified (reinstall with --force to overwrite)\n' "$skill"
        elif [ "$inst_hash" != "$src_hash" ]; then
          printf '%-32s outdated (re-run install-skills.sh)\n' "$skill"
          RC=1
        else
          printf '%-32s up-to-date\n' "$skill"
        fi
        ;;

      uninstall)
        if [ -e "$dest" ] || [ -L "$dest" ]; then
          rm -rf "$dest"
          lock_del "$skill"
          echo "removed $skill"
        fi
        ;;

      install)
        mkdir -p "$TARGET"
        if [ -e "$dest" ] && [ ! -L "$dest" ] && [ -z "$FORCE" ]; then
          inst_hash="$(dir_hash "$dest")"
          lock_hash="$(lock_get "$skill")"
          if [ -n "$lock_hash" ] && [ "$inst_hash" != "$lock_hash" ]; then
            echo "refusing to overwrite locally-modified skill '$skill' (use --force)" >&2
            RC=1
            continue
          fi
        fi
        rm -rf "$dest"
        if [ "$MODE" = "symlink" ]; then
          ln -s "${src%/}" "$dest"
        else
          cp -R "${src%/}" "$dest"
        fi
        lock_set "$skill" "$plugin" "$version" "$MODE" "$(dir_hash "$src")"
        echo "installed $skill -> $dest ($MODE)"
        ;;
    esac
  done
done

if [ "$ACTION" = "install" ] && [ "$RC" -eq 0 ]; then
  echo
  echo "done. Codex CLI and Cursor auto-load skills from $TARGET"
fi
exit "$RC"
