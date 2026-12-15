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

# Every runner is a pinned hosted label: actionlint accepts ubuntu-26.04 and refuses a self-hosted pool name,
# so a stale arc-* label cannot slip back in through the config.
rm -rf "$t/.github/actions/bad"
cat > "$t/.github/workflows/hosted-probe.yml" <<'Y'
name: hosted-probe
on: workflow_dispatch
permissions:
  contents: read
jobs:
  j:
    runs-on: ubuntu-26.04
    timeout-minutes: 5
    steps:
      - run: echo hi
Y
bash "$t/scripts/ci/workflow-lint.sh" >"$t/out" 2>&1; rc=$?
if [ "$rc" = 0 ]; then ok "a job on ubuntu-26.04 lints clean"; else bad "a job on ubuntu-26.04: rc $rc, want 0"; grep -iE 'runs-on|label|26.04' "$t/out" | head -3 | sed 's/^/     /'; fi
sed -i 's/runs-on: ubuntu-26.04/runs-on: arc-restact/' "$t/.github/workflows/hosted-probe.yml"
bash "$t/scripts/ci/workflow-lint.sh" >"$t/out" 2>&1; rc=$?
if [ "$rc" != 0 ] && grep -q 'arc-restact' "$t/out"; then ok "a job on arc-restact is refused as an unknown label (rc $rc)"; else bad "a job on arc-restact passed lint or was refused for another reason (rc $rc)"; fi
# The pinned actionlint does not know ubuntu-26.04, so the config may list that one label and nothing else.
if grep -qE '^ *- ' .github/actionlint.yaml && grep -E '^ *- ' .github/actionlint.yaml | grep -qvE '^ *- ubuntu-26\.04$'; then bad ".github/actionlint.yaml lists a label other than ubuntu-26.04"; else ok ".github/actionlint.yaml lists no arc-* or other pool label"; fi

exit "$fail"
