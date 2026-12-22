#!/usr/bin/env bash
# Self-test of check-runner-routing.py. The mutations run against a self-contained good tree, so a
# refusal firing proves the guard saw the mutation, not that the real tree happens to be broken.
# The rule: every runs-on is a pinned hosted label from the script's allowlist, and every job has a timeout.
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
# expect_names LABEL DIR PATTERN: the guard refuses (rc 1) and its report matches PATTERN, so a refusal for another reason does not count.
expect_names() { python3 -I "$G" "$2" "$t/empty" >"$t/out" 2>&1; rc=$?
  if [ "$rc" = 1 ] && grep -qiE -- "$3" "$t/out"; then ok "$1 (rc 1, names it)"; else bad "$1: rc $rc, report does not match /$3/"; sed 's/^/     /' "$t/out" | head -5; fi; }
edit() { python3 -I - "$1" "$2" <<'PY' || { echo "FAIL the mutation did not apply: $2"; exit 2; }
import sys
p, code = sys.argv[1], sys.argv[2]
s = open(p).read(); ns = {"s": s}
exec(code, ns)
assert ns["s"] != s, "edit changed nothing"
open(p, "w").write(ns["s"])
PY
}
# swap OLD NEW: replace the first job's runs-on line in hosted.yml (the 'heavy' job, which carries timeout-minutes: 30).
swap() { good; edit "$t/w/hosted.yml" "s = s.replace('    runs-on: ubuntu-26.04\n    timeout-minutes: 30', '''$1\n    timeout-minutes: 30''', 1)"; }

good() { rm -rf "$t/w"; mkdir -p "$t/w"; cat >"$t/w/hosted.yml" <<'YML'
name: hosted
on:
  schedule:
    - cron: '41 4 * * *'
  workflow_dispatch:
  pull_request:
jobs:
  heavy:
    runs-on: ubuntu-26.04
    timeout-minutes: 30
    steps:
      - run: echo work
  expr-timeout:
    runs-on: ubuntu-26.04
    timeout-minutes: ${{ inputs.lanes == '1' && 130 || 65 }}
    steps:
      - run: echo work
  matrix:
    runs-on: ${{ matrix.os }}
    timeout-minutes: 90
    strategy:
      matrix:
        include:
          - os: macos-15
          - os: ubuntu-24.04-arm
    steps:
      - run: echo m
YML
}

good;  expect "good tree" "$t/w" 0
python3 -I "$G" >"$t/out" 2>&1; rc=$?; [ "$rc" = 0 ] && ok "the real tree, default scan (rc 0)" || { bad "the real tree: rc $rc, want 0"; head -5 "$t/out" | sed 's/^/     /'; }
# The real workflows carry no routed or floating label at all, so the files meet the rule, not a lenient script.
if grep -rnE 'runs-on:.*(arc-|self-hosted|-latest|repository\.private)' .github/workflows >"$t/out" 2>&1; then bad "a real workflow still routes or floats its runner"; head -5 "$t/out" | sed 's/^/     /'; else ok "no real workflow routes or floats its runner"; fi
if grep -rn "runner.environment" .github/workflows >"$t/out" 2>&1; then bad "a real workflow still carries a runner-refusal step"; head -3 "$t/out" | sed 's/^/     /'; else ok "no real workflow carries a runner-refusal step"; fi

# Every runs-on is a pinned hosted label from the allowlist.
swap '    runs-on: ubuntu-latest'
expect_names "ubuntu-latest" "$t/w" 'ubuntu-latest|hosted label|allow'
swap '    runs-on: ubuntu-24.04';       expect "a pinned label that is not on the allowlist (ubuntu-24.04)" "$t/w" 1
swap '    runs-on: ubuntu-22.04';       expect "an older pinned label (ubuntu-22.04)" "$t/w" 1
swap '    runs-on: macos-latest';       expect "macos-latest" "$t/w" 1
swap '    runs-on: windows-latest';     expect "windows-latest" "$t/w" 1
swap '    runs-on: windows-2025';       expect "a pinned windows label that is not on the allowlist" "$t/w" 1
swap '    runs-on: self-hosted';        expect "self-hosted" "$t/w" 1
swap '    runs-on: [self-hosted, linux]'; expect "a self-hosted label list" "$t/w" 1
swap '    runs-on: [ubuntu-26.04]';     expect "a label list, even of an allowed label" "$t/w" 1
swap '    runs-on:\n      group: pool'; expect "a runner group" "$t/w" 1
swap '    runs-on: arc-light';          expect "a bare arc-light label" "$t/w" 1
swap '    runs-on: arc-restact';        expect "a bare arc-restact label" "$t/w" 1
swap "    runs-on: \${{ github.event.repository.private == true && 'arc-light' || 'ubuntu-latest' }}"
expect_names "a visibility-routed expression" "$t/w" 'ubuntu-latest|routed|hosted label|allow|expression'
swap "    runs-on: \${{ github.event.repository.private == true && 'ubuntu-26.04' || 'ubuntu-26.04' }}"
expect "a visibility expression even when both sides are allowed" "$t/w" 1
swap '    runs-on: ${{ vars.RUNNER }}';    expect "a vars label" "$t/w" 1
swap '    runs-on: ${{ inputs.runner }}';  expect "an inputs label" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('    runs-on: ubuntu-26.04\n    timeout-minutes: 30', '    timeout-minutes: 30', 1)"
expect "a job with no runs-on" "$t/w" 1
good; cp "$t/w/hosted.yml" "$t/w/extra.yaml"; edit "$t/w/extra.yaml" "s = s.replace('    runs-on: ubuntu-26.04\n    timeout-minutes: 30', '    runs-on: ubuntu-latest\n    timeout-minutes: 30', 1)"
expect "ubuntu-latest in a .yaml file" "$t/w" 1

# matrix.os is allowed only when every value is on the allowlist.
good; edit "$t/w/hosted.yml" "s = s.replace('os: macos-15', 'os: self-hosted', 1)";     expect "matrix.os with a self-hosted value" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('os: macos-15', 'os: macos-latest', 1)";    expect "matrix.os with a floating value" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('os: macos-15', 'os: ubuntu-latest', 1)";   expect "matrix.os with ubuntu-latest" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('os: macos-15', 'os: arc-restact', 1)";     expect "matrix.os with an arc label" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('os: macos-15', 'os: \${{ vars.MAC }}', 1)"; expect "matrix.os with an expression value" "$t/w" 1
INC='        include:\n          - os: macos-15\n          - os: ubuntu-24.04-arm\n'
good; edit "$t/w/hosted.yml" "s = s.replace('$INC', '        os: [macos-15, ubuntu-latest]\n')"
expect "matrix.os list form with a floating value" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('$INC', '        os: [macos-15, ubuntu-24.04-arm]\n')"
expect "matrix.os list form of allowed values" "$t/w" 0
good; edit "$t/w/hosted.yml" "s = s.replace('$INC', '        os: \${{ fromJSON(vars.OSES) }}\n')"
expect "matrix.os from an expression" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('$INC', '        os: []\n')"
expect "an empty matrix.os list" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('$INC', '$INC          - target: x\n')"
expect "an include row with no os" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('    strategy:\n      matrix:\n$INC', '')"
expect "matrix.os with no matrix" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('\${{ matrix.os }}', '\${{ matrix.runner }}', 1)"
expect "another matrix key" "$t/w" 1

# Every job has a timeout (an integer or an expression), in every workflow file.
good; edit "$t/w/hosted.yml" "s = s.replace('    timeout-minutes: 30\n', '', 1)"
expect_names "a job without timeout-minutes" "$t/w" 'timeout'
good; edit "$t/w/hosted.yml" "s = s.replace('    timeout-minutes: 90\n', '', 1)";  expect "a matrix job without timeout-minutes" "$t/w" 1
good; edit "$t/w/hosted.yml" "import re; s = re.sub(r'    timeout-minutes: [$][{][{].*\n', '', s, count=1)"
expect "an expression-timeout job without timeout-minutes" "$t/w" 1
good; cp "$t/w/hosted.yml" "$t/w/second.yml"; edit "$t/w/second.yml" "s = s.replace('    timeout-minutes: 30\n', '', 1)"
expect "a job without timeout-minutes in a second workflow file" "$t/w" 1
good; cp "$t/w/hosted.yml" "$t/w/second.yaml"; edit "$t/w/second.yaml" "s = s.replace('    timeout-minutes: 30\n', '', 1)"
expect "a job without timeout-minutes in a .yaml file" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('    timeout-minutes: 30\n', '    timeout-minutes: 0\n', 1)";    expect "a zero timeout" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('    timeout-minutes: 30\n', '    timeout-minutes: null\n', 1)"; expect "a null timeout" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('    timeout-minutes: 30\n', '    timeout-minutes: \"30\"\n', 1)"; expect "a quoted-string timeout" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('    timeout-minutes: 30\n', '    timeout-minutes: abc\n', 1)"; expect "a non-numeric string timeout" "$t/w" 1

# Entry points the allowlist refuses.
good; edit "$t/w/hosted.yml" "s = s.replace('  pull_request:', '  pull_request_target:', 1)"
expect "pull_request_target" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('  heavy:\n    runs-on: ubuntu-26.04\n    timeout-minutes: 30\n    steps:\n      - run: echo work\n', '  heavy:\n    uses: ./.github/workflows/x.yml\n', 1)"
expect "reusable-workflow job" "$t/w" 1

# No repository id is a routing key, and no literal id survives anywhere scanned.
good; edit "$t/w/hosted.yml" "s = s.replace('echo m', 'echo \${{ github.Repository_Id }}')"
expect "mixed-case repository_id in a workflow" "$t/w" 1
good; edit "$t/w/hosted.yml" "s = s.replace('echo m', 'test \"\$GITHUB_REPOSITORY_ID\" = 1')"
expect "GITHUB_REPOSITORY_ID in a workflow" "$t/w" 1
good; mkdir "$t/docs"; echo "routes on repository id $ID" >"$t/docs/note.md"
expect "repository id literal in a scanned doc" "$t/w" 1 "$t/docs"
good; mkdir -p "$t/scr"; echo "[ \"\$REPO_ID\" != $ID ]" >"$t/scr/x.sh"
expect "repository id literal in a scanned script" "$t/w" 1 "$t/scr"
good; edit "$t/w/hosted.yml" "s = s.replace('echo m', 'echo $ID')"
expect "repository id literal in a workflow" "$t/w" 1

# The real workflows, copied: a regression of one real job is caught.
real() { rm -rf "$t/real"; cp -r .github/workflows "$t/real"; }
real; expect "the real workflows" "$t/real" 0
for f in ci nightly release docker quickjs-watch weekly-package docs-site; do
  real; edit "$t/real/$f.yml" "import re; s = re.sub(r'runs-on: [^\n]*', 'runs-on: macos-latest', s, count=1)"
  expect "$f.yml with a job on a floating label" "$t/real" 1
  real; edit "$t/real/$f.yml" "import re; s = re.sub(r'\n    timeout-minutes: [^\n]*', '', s, count=1)"
  expect "$f.yml with a job that lost its timeout" "$t/real" 1
done

# weekly-package runs only once the repository is public.
real; good; cp "$t/real/weekly-package.yml" "$t/w/weekly-package.yml"
expect "weekly-package with its public-only gate" "$t/w" 0
edit "$t/w/weekly-package.yml" "s = s.replace('private != true', 'private == true')"
expect "weekly-package gate inverted" "$t/w" 1
good; cp "$t/real/weekly-package.yml" "$t/w/weekly-package.yml"
edit "$t/w/weekly-package.yml" "s = s.replace('    if: \${{ github.event.repository.private != true }}\n', '')"
expect "weekly-package gate dropped" "$t/w" 1

exit "$fail"
