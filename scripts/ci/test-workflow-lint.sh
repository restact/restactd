#!/usr/bin/env bash
# Self-test of workflow-lint.sh: a clean copy of the tree passes, and a composite action whose step
# uses `shell: sh` (which the composite-action shellcheck pass refuses) fails instead of passing quietly.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
t=$(mktemp -d "${TMPDIR:-/tmp}/test-workflow-lint.XXXXXX"); trap 'rm -rf "$t"' EXIT

mkdir -p "$t/scripts/ci"
cp scripts/ci/workflow-lint.sh scripts/ci/composite_run_blocks.py "$t/scripts/ci/"
cp -r .github "$t/.github"
cp mise.toml "$t/mise.toml"
export MISE_TRUSTED_CONFIG_PATHS="$t"
git init -q "$t"  # actionlint looks for a repository root

bash "$t/scripts/ci/workflow-lint.sh" >/dev/null 2>&1; rc=$?
if [ "$rc" = 0 ]; then ok "clean tree (rc 0)"; else bad "clean tree: rc $rc, want 0"; fi

mkdir -p "$t/.github/actions/bad"
cat > "$t/.github/actions/bad/action.yml" <<'Y'
name: bad
description: a step that is not bash
runs:
  using: composite
  steps:
    - shell: sh
      run: echo hi
Y
bash "$t/scripts/ci/workflow-lint.sh" >/dev/null 2>&1; rc=$?
if [ "$rc" != 0 ]; then ok "composite step with shell: sh fails (rc $rc)"; else bad "composite step with shell: sh passed"; fi

exit "$fail"
