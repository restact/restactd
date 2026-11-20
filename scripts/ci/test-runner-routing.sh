#!/usr/bin/env bash
# Self-test of check-runner-routing.py: the real tree passes; each way a job can leave the allowlist fails.
set -u
cd "$(dirname "$0")/../.." || exit 2
G=scripts/ci/check-runner-routing.py
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
t=$(mktemp -d "${TMPDIR:-/tmp}/test-runner-routing.XXXXXX"); trap 'rm -rf "$t"' EXIT
expect() { python3 -I "$G" "$2" >/dev/null 2>&1; rc=$?; [ "$rc" = "$3" ] && ok "$1 (rc $rc)" || bad "$1: rc $rc, want $3"; }
fresh() { rm -rf "$t/w"; mkdir -p "$t/w"; cp .github/workflows/*.yml "$t/w/"; }
# edit FILE PYTHON-EXPR-ON-s: rewrites s
edit() { python3 -I - "$1" "$2" <<'PY'
import sys
p, code = sys.argv[1], sys.argv[2]
s = open(p).read(); ns = {"s": s}
exec(code, ns)
assert ns["s"] != s, "edit changed nothing"
open(p, "w").write(ns["s"])
PY
}
R="runs-on: \${{ github.repository_id == '1255628624' && 'arc-light' || 'ubuntu-latest' }}"

expect "real tree" .github/workflows 0

fresh; edit "$t/w/nightly.yml" "s = s.replace(\"$R\", 'runs-on: arc-light')"
expect "bare arc label" "$t/w" 1
fresh; edit "$t/w/nightly.yml" "s = s.replace(\"$R\", 'runs-on: self-hosted')"
expect "self-hosted" "$t/w" 1
fresh; edit "$t/w/nightly.yml" "s = s.replace(\"$R\", 'runs-on: \${{ vars.RUNNER }}')"
expect "vars label" "$t/w" 1
fresh; edit "$t/w/nightly.yml" "s = s.replace(\"== '1255628624'\", \"!= '1255628624'\")"
expect "weakened expression" "$t/w" 1
fresh; edit "$t/w/nightly.yml" "s = s.replace(\"== '1255628624' && 'arc\", \"== '1' && 'arc\")"
expect "different id literal" "$t/w" 1
fresh; cp "$t/w/nightly.yml" "$t/w/extra.yaml"; edit "$t/w/extra.yaml" "s = s.replace(\"$R\", 'runs-on: arc-light')"
expect "bare arc label in a .yaml file" "$t/w" 1
fresh; edit "$t/w/nightly.yml" "s = s.replace(\"runner.environment != 'github-hosted'\", \"runner.environment == 'self-hosted'\")"
expect "refusal step weakened" "$t/w" 1
fresh; edit "$t/w/nightly.yml" "s = s.replace('exit 1', 'exit 0', 1)"
expect "refusal step exits 0" "$t/w" 1
fresh; edit "$t/w/nightly.yml" "import re; s = re.sub(r'      # Defence in depth.*?exit 1\n', '', s, flags=re.S)"
expect "refusal step missing" "$t/w" 1
fresh; edit "$t/w/nightly.yml" "import re; m = re.search(r'      # Defence in depth.*?exit 1\n', s, flags=re.S); g = m.group(0); s = s.replace(g, ''); s = s.replace('      - name: check pins', g + '      - name: check pins', 1) if False else s.replace('    steps:\n', '    steps:\n      - run: echo first\n' + g, 1)"
expect "refusal step reordered" "$t/w" 1
fresh; edit "$t/w/docs-site.yml" "s = s.replace('  pull_request:', '  pull_request_target:', 1)"
expect "pull_request_target" "$t/w" 1
fresh; edit "$t/w/docs-site.yml" "s = s.replace('    runs-on: ubuntu-latest\n', '    uses: ./.github/workflows/x.yml\n', 1)"
expect "reusable-workflow job" "$t/w" 1
fresh; edit "$t/w/release.yml" "s = s.replace('os: macos-15', 'os: self-hosted', 1)"
expect "matrix.os with a self-hosted value" "$t/w" 1

exit "$fail"
