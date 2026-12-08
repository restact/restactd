#!/usr/bin/env bash
# Self-test of check-runner-routing.py. The mutations run against a self-contained good tree, so a
# refusal firing proves the guard saw the mutation, not that the real tree happens to be broken.
set -u
cd "$(dirname "$0")/../.." || exit 2
G=scripts/ci/check-runner-routing.py
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
t=$(mktemp -d "${TMPDIR:-/tmp}/test-runner-routing.XXXXXX"); trap 'rm -rf "$t"' EXIT
# The id of the repository that went public, split so this file does not carry it.
ID="12556""28624"
# expect LABEL DIR RC [SCAN_DIR]: SCAN_DIR defaults to an empty directory so only the workflows are judged.
mkdir "$t/empty"
expect() { python3 -I "$G" "$2" "${4:-$t/empty}" >"$t/out" 2>&1; rc=$?; [ "$rc" = "$3" ] && ok "$1 (rc $rc)" || { bad "$1: rc $rc, want $3"; sed 's/^/     /' "$t/out" | head -5; }; }
edit() { python3 -I - "$1" "$2" <<'PY'
import sys
p, code = sys.argv[1], sys.argv[2]
s = open(p).read(); ns = {"s": s}
exec(code, ns)
assert ns["s"] != s, "edit changed nothing"
open(p, "w").write(ns["s"])
PY
}

good() { rm -rf "$t/w"; mkdir -p "$t/w"; cat >"$t/w/routed.yml" <<'YML'
name: routed
on:
  schedule:
    - cron: '41 4 * * *'
  workflow_dispatch:
  pull_request:
jobs:
  heavy:
    runs-on: ${{ github.event.repository.private == true && 'arc-light' || 'ubuntu-latest' }}
    steps:
      # Defence in depth against our own misconfiguration; the control is runner registration.
      - name: refuse a non-hosted runner unless the repository is private
        if: ${{ runner.environment != 'github-hosted' }}
        env:
          GH_TOKEN: ${{ github.token }}
        run: |
          visibility=$(gh api "repos/$GITHUB_REPOSITORY" --jq .private) || visibility=error
          if [ "$visibility" != true ]; then
            echo "::error::self-hosted runners serve only a private repository" >&2
            exit 1
          fi
      - run: echo work
  hosted:
    runs-on: ubuntu-latest
    steps:
      - run: echo hosted
  matrix:
    runs-on: ${{ matrix.os }}
    strategy:
      matrix:
        include:
          - os: macos-15
          - os: ubuntu-24.04
    steps:
      - run: echo m
YML
}

good;  expect "good tree" "$t/w" 0
python3 -I "$G" >"$t/out" 2>&1; rc=$?; [ "$rc" = 0 ] && ok "the real tree, default scan (rc 0)" || { bad "the real tree: rc $rc, want 0"; head -5 "$t/out" | sed 's/^/     /'; }

# The routed form is exactly the visibility test.
good; edit "$t/w/routed.yml" "s = s.replace('private == true', 'private != true')"
expect "inverted visibility test" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace('private == true', 'private')"
expect "truthy visibility test (not == true)" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace('github.event.repository.private == true', \"github.repository_id == '$ID'\")"
expect "old repository-id routing" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace('github.event.repository.private == true', \"github.repository_id == '1'\")"
expect "any repository_id routing" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace(\"|| 'ubuntu-latest' }}\", \"|| 'self-hosted' }}\", 1)"
expect "fallback label is not hosted" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace(\"'arc-light'\", \"'self-hosted'\")"
expect "routed to self-hosted" "$t/w" 1
good; edit "$t/w/routed.yml" "import re; s = re.sub(r'runs-on: \\$\\{\\{ github.event.repository.private.*?\\}\\}', 'runs-on: arc-light', s, count=1)"
expect "bare arc label" "$t/w" 1
good; edit "$t/w/routed.yml" "import re; s = re.sub(r'runs-on: \\$\\{\\{ github.event.repository.private.*?\\}\\}', 'runs-on: self-hosted', s, count=1)"
expect "self-hosted" "$t/w" 1
good; edit "$t/w/routed.yml" "import re; s = re.sub(r'runs-on: \\$\\{\\{ github.event.repository.private.*?\\}\\}', 'runs-on: \${{ vars.RUNNER }}', s, count=1)"
expect "vars label" "$t/w" 1
good; cp "$t/w/routed.yml" "$t/w/extra.yaml"; edit "$t/w/extra.yaml" "import re; s = re.sub(r'runs-on: \\$\\{\\{ github.event.repository.private.*?\\}\\}', 'runs-on: arc-light', s, count=1)"
expect "bare arc label in a .yaml file" "$t/w" 1

# The refusal step stays first and fails closed.
good; edit "$t/w/routed.yml" "s = s.replace(\"runner.environment != 'github-hosted'\", \"runner.environment == 'self-hosted'\")"
expect "refusal step condition weakened" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace(\"runner.environment != 'github-hosted' }}\", \"runner.environment != 'github-hosted' && github.event_name != 'schedule' }}\")"
expect "refusal step skipped on schedule" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace('exit 1', 'exit 0', 1)"
expect "refusal step exits 0" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace('gh api \"repos/\$GITHUB_REPOSITORY\" --jq .private', 'echo true')"
expect "refusal step does not ask the API" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace('        env:\n          GH_TOKEN: \${{ github.token }}\n', '')"
expect "refusal step has no token" "$t/w" 1
good; edit "$t/w/routed.yml" "import re; s = re.sub(r'      # Defence.*?      - run: echo work', '      - run: echo work', s, flags=re.S)"
expect "refusal step missing" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace('    steps:\n      # Defence', '    steps:\n      - run: echo first\n      # Defence', 1)"
expect "refusal step reordered" "$t/w" 1

# Entry points the allowlist has always refused.
good; edit "$t/w/routed.yml" "s = s.replace('  pull_request:', '  pull_request_target:', 1)"
expect "pull_request_target" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace('  hosted:\n    runs-on: ubuntu-latest\n', '  hosted:\n    uses: ./.github/workflows/x.yml\n', 1)"
expect "reusable-workflow job" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace('os: macos-15', 'os: self-hosted', 1)"
expect "matrix.os with a self-hosted value" "$t/w" 1

# No literal repository id survives anywhere scanned.
good; mkdir "$t/docs"; echo "routes on repository id $ID" >"$t/docs/note.md"
expect "repository id literal in a scanned doc" "$t/w" 1 "$t/docs"
good; mkdir -p "$t/scr"; echo "[ \"\$REPO_ID\" != $ID ]" >"$t/scr/x.sh"
expect "repository id literal in a scanned script" "$t/w" 1 "$t/scr"
good; edit "$t/w/routed.yml" "s = s.replace('echo hosted', 'echo $ID')"
expect "repository id literal in a workflow" "$t/w" 1

# Behaviour of the refusal step: run its script with a stub gh. Only a confirmed private repository passes.
step_rc() { # workflow stub-body
  python3 -I - "$1" "$2" <<'PY'
import sys, yaml, os, subprocess, tempfile
wf, body = sys.argv[1], sys.argv[2]
d = yaml.safe_load(open(wf))
bin_ = tempfile.mkdtemp(dir=os.environ.get("TMPDIR", "/tmp"))
gh = os.path.join(bin_, "gh"); open(gh, "w").write("#!/bin/sh\n" + body + "\n"); os.chmod(gh, 0o755)
env = {"PATH": bin_ + ":/usr/bin:/bin", "GITHUB_REPOSITORY": "o/r", "GH_TOKEN": "t"}
jobs = [j for j in d["jobs"].values() if "arc-" in str(j.get("runs-on", ""))]
assert jobs, "no routed job"
codes = {subprocess.run(["bash", "-e", "-o", "pipefail", "-c", j["steps"][0]["run"]], env=env, capture_output=True).returncode for j in jobs}
print(0 if codes == {0} else max(codes) or 1)
PY
}
step_check() { # label workflow stub want
  got=$(step_rc "$2" "$3" 2>&1 | tail -1); [ "$got" = "$4" ] && ok "refusal step: $1 -> $got" || bad "refusal step: $1 -> $got, want $4"
}
good
for wf in "$t/w/routed.yml" .github/workflows/nightly.yml; do
  n=$(basename "$wf")
  step_check "$n private repository passes" "$wf" 'echo true' 0
  step_check "$n public repository refuses" "$wf" 'echo false' 1
  step_check "$n empty answer refuses" "$wf" 'echo ""' 1
  step_check "$n null answer refuses" "$wf" 'echo null' 1
  step_check "$n API error refuses" "$wf" 'echo "HTTP 403" >&2; exit 1' 1
  step_check "$n API error printing true refuses" "$wf" 'echo true; exit 1' 1
done

exit "$fail"
