#!/usr/bin/env bash
# Lint the GitHub workflows and composite actions: actionlint (expressions, schema, shellcheck over
# every workflow run: block), shellcheck over the composite actions' run: blocks (actionlint reads
# workflow files only), and zizmor (workflow security). Versions are pinned in mise.toml; a tool
# that is not on PATH is run through `mise exec`.
# Config: .github/actionlint.yaml, .github/zizmor.yml.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
cd "$here/../.."

# Run TOOL ARGS... from PATH, else through mise; exit 2 when neither can.
run() {
  local tool="$1"; shift
  if command -v "$tool" >/dev/null 2>&1; then
    "$tool" "$@"
  elif command -v mise >/dev/null 2>&1; then
    mise exec -- "$tool" "$@"
  else
    echo "workflow-lint: $tool not found and mise is not installed; run 'make bootstrap' (it is pinned in mise.toml)" >&2
    exit 2
  fi
}

# actionlint finds shellcheck on PATH; with actionlint under mise exec, so does shellcheck.
if command -v actionlint >/dev/null 2>&1 && ! command -v shellcheck >/dev/null 2>&1 && command -v mise >/dev/null 2>&1; then
  mise exec -- actionlint -color
else
  run actionlint -color
fi

tmp="$(mktemp -d "${TMPDIR:-/tmp}/workflow-lint.XXXXXX")"; trap 'rm -rf "$tmp"' EXIT
shopt -s nullglob
actions=(.github/actions/*/action.yml .github/actions/*/action.yaml)
if [ "${#actions[@]}" -gt 0 ]; then
  # Through a file, so set -e sees the helper's exit code (a process substitution would hide it).
  python3 -I "$here/composite_run_blocks.py" "$tmp" "${actions[@]}" > "$tmp/blocks.list"
  mapfile -t blocks < "$tmp/blocks.list"
  [ "${#blocks[@]}" -eq 0 ] || run shellcheck -s bash "${blocks[@]}"
fi

run zizmor --offline --no-progress .github
echo "workflow-lint: ok"
