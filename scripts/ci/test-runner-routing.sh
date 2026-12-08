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
# This repository's id, split so this file does not carry it.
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
            echo "::error::the repository is not confirmed private: jobs run on GitHub-hosted runners only" >&2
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

# Behaviour of the refusal step: run EVERY routed job's first step, in every workflow given, with a stub gh.
# Only a confirmed private repository passes; the answer is 0 (all pass), 1 (all refuse) or mixed.
step_rc() { # stub-body workflow...
  python3 -I - "$@" <<'PY'
import sys, yaml, os, subprocess, tempfile
body, wfs = sys.argv[1], sys.argv[2:]
bin_ = tempfile.mkdtemp(dir=os.environ.get("TMPDIR", "/tmp"))
gh = os.path.join(bin_, "gh"); open(gh, "w").write("#!/bin/sh\n" + body + "\n"); os.chmod(gh, 0o755)
env = {"PATH": bin_ + ":/usr/bin:/bin", "GITHUB_REPOSITORY": "o/r", "GH_TOKEN": "t"}
codes = []
for wf in wfs:
    for j in yaml.safe_load(open(wf))["jobs"].values():
        if "arc-" in str(j.get("runs-on", "")):
            codes.append(subprocess.run(["bash", "-e", "-o", "pipefail", "-c", j["steps"][0]["run"]], env=env, capture_output=True).returncode)
assert codes, "no routed job"
print(0 if all(c == 0 for c in codes) else 1 if all(c != 0 for c in codes) else "mixed")
PY
}
step_check() { # label want stub workflow...
  label=$1; want=$2; stub=$3; shift 3
  got=$(step_rc "$stub" "$@" 2>&1 | tail -1); [ "$got" = "$want" ] && ok "refusal step: $label -> $got" || bad "refusal step: $label -> $got, want $want"
}
step_cases() { # name workflow...
  n=$1; shift
  step_check "$n private repository passes" 0 'echo true' "$@"
  step_check "$n public repository refuses" 1 'echo false' "$@"
  step_check "$n empty answer refuses" 1 'echo ""' "$@"
  step_check "$n null answer refuses" 1 'echo null' "$@"
  step_check "$n API error refuses" 1 'echo "HTTP 403" >&2; exit 1' "$@"
  step_check "$n API error printing true refuses" 1 'echo true; exit 1' "$@"
}
good
step_cases "the fixture" "$t/w/routed.yml"
step_cases "every real job in every workflow" .github/workflows/*.yml

# The real workflows, copied: each fail-open edit of one job's refusal step is caught by the guard, and
# the behaviour test sees the job that no longer refuses.
real() { rm -rf "$t/real"; cp -r .github/workflows "$t/real"; }
nth() { # file old new n: replace the n-th occurrence only
  edit "$1" "p = s.split('''$2'''); assert len(p) > $4; s = '''$2'''.join(p[:$4]) + '''$3''' + '''$2'''.join(p[$4:])"
}
real; expect "the real workflows" "$t/real" 0
FAILOPEN='|| visibility=error'
real; nth "$t/real/ci.yml" "$FAILOPEN" '|| visibility=true' 2
expect "ci.yml lint-test refusal passes on an API error" "$t/real" 1
step_check "ci.yml lint-test mutant is seen" mixed 'echo "HTTP 403" >&2; exit 1' "$t/real"/*.yml
real; nth "$t/real/ci.yml" 'if [ "$visibility" != true ]; then' 'if [ "$visibility" = false ]; then' 4
expect "ci.yml suites refusal passes on a null answer" "$t/real" 1
step_check "ci.yml suites mutant is seen" mixed 'echo null' "$t/real"/*.yml
real; nth "$t/real/quickjs-watch.yml" "$FAILOPEN" '|| visibility=true' 1
expect "quickjs-watch.yml refusal passes on an API error" "$t/real" 1
step_check "quickjs-watch.yml mutant is seen" mixed 'echo "HTTP 403" >&2; exit 1' "$t/real"/*.yml
real; nth "$t/real/nightly.yml" "$FAILOPEN" '|| visibility=true' 2
expect "nightly.yml image-pins refusal passes on an API error" "$t/real" 1
step_check "nightly.yml image-pins mutant is seen" mixed 'echo "HTTP 403" >&2; exit 1' "$t/real"/*.yml
real; nth "$t/real/ci.yml" "        if: \${{ runner.environment != 'github-hosted' }}
" "        if: \${{ runner.environment != 'github-hosted' }}
        continue-on-error: true
" 5
expect "ci.yml refusal step with continue-on-error" "$t/real" 1
real; nth "$t/real/ci.yml" "          GH_TOKEN: \${{ github.token }}
        run: |
          visibility" "          GH_TOKEN: \${{ github.token }}
        shell: sh
        run: |
          visibility" 3
expect "ci.yml refusal step with another shell" "$t/real" 1

# The ids are matched in any case, and as the environment variable.
good; edit "$t/w/routed.yml" "s = s.replace('echo hosted', 'echo \${{ github.Repository_Id }}')"
expect "mixed-case repository_id in a workflow" "$t/w" 1
good; edit "$t/w/routed.yml" "s = s.replace('echo hosted', 'test \"\$GITHUB_REPOSITORY_ID\" = 1')"
expect "GITHUB_REPOSITORY_ID in a workflow" "$t/w" 1

# weekly-package runs only once the repository is public.
good; cp "$t/real/weekly-package.yml" "$t/w/weekly-package.yml"
expect "weekly-package with its public-only gate" "$t/w" 0
edit "$t/w/weekly-package.yml" "s = s.replace('private != true', 'private == true')"
expect "weekly-package gate inverted" "$t/w" 1
good; cp "$t/real/weekly-package.yml" "$t/w/weekly-package.yml"
edit "$t/w/weekly-package.yml" "s = s.replace('    if: \${{ github.event.repository.private != true }}\n', '')"
expect "weekly-package gate dropped" "$t/w" 1

exit "$fail"
