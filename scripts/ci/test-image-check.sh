#!/usr/bin/env bash
# Static self-test for the image scripts (restact#525): no Docker needed.
#   - each script refuses a missing or empty IMAGE with exit 2 (usage, not a verdict);
#   - docker.yml is dispatch-only (no push trigger, no docker push), runs both scripts on the build and is
#     routed to arc-restact with the guard (restact#485 T11);
#   - negatives: a workflow missing a script step, with a push trigger, pushing, or on a hosted literal, is rejected;
#   - `make image-check` runs both.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
W=${RESTACT_TEST_WORKFLOW:-.github/workflows/docker.yml}
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-image-check.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

# runs_count FILE SCRIPT: how many times the workflow runs scripts/ci/SCRIPT.sh.
runs_count() { grep -c "scripts/ci/$2.sh" "$1"; }
# dispatch_only FILE: the workflow is the dev validation only (restact#485 T11): the only trigger is
# workflow_dispatch (no push, tag or pull_request key) and nothing pushes an image.
dispatch_only() {
  python3 -I - "$1" <<'PY'
import sys, yaml
raw = open(sys.argv[1]).read()
d = yaml.safe_load(raw)
on = d.get('on', d.get(True))
assert set(on) == {'workflow_dispatch'}, on
text = '\n'.join(l for l in raw.split('\n') if not l.lstrip().startswith('#'))
for pat in ('docker push', 'push: true', '--push', 'docker/login-action', 'ghcr.io'):
    assert pat not in text, pat
PY
}
# routed_ok FILE: every job is the routed arc-restact expression with the fail-closed guard first.
routed_ok() {
  python3 -I - "$1" <<'PY'
import sys, yaml
d = yaml.safe_load(open(sys.argv[1]))
want = "${{ github.event.repository.private == true && 'arc-restact' || 'ubuntu-latest' }}"
assert d['jobs']
for n, j in d['jobs'].items():
    assert j.get('runs-on') == want, (n, j.get('runs-on'))
    g = j['steps'][0]
    assert str(g.get('if', '')).replace(' ', '') == "${{runner.environment!='github-hosted'}}", n
    assert (g.get('env') or {}).get('GH_TOKEN') == '${{ github.token }}', n
    assert 'gh api "repos/$GITHUB_REPOSITORY" --jq .private' in g.get('run', '') and 'exit 1' in g.get('run', ''), n
PY
}

for s in image-structure image-boot-smoke; do
  f=scripts/ci/$s.sh
  [ -x "$f" ] || { bad "$f is missing or not executable"; continue; }
  bash "$f" >/dev/null 2>&1; rc=$?
  [ "$rc" -eq 2 ] && ok "$s with no IMAGE exits 2" || bad "$s with no IMAGE exited $rc, want 2"
  bash "$f" '' >/dev/null 2>&1; rc=$?
  [ "$rc" -eq 2 ] && ok "$s with an empty IMAGE exits 2" || bad "$s with an empty IMAGE exited $rc, want 2"
  n=$(runs_count "$W" "$s")
  [ "$n" -ge 1 ] && ok "docker.yml runs $s on the build" || bad "docker.yml never runs $s"
  grep -q "scripts/ci/$s.sh" Makefile && ok "Makefile runs $s" || bad "Makefile does not run $s"
done

# Release mode (restact#485 T8): the flags are parsed BEFORE any docker call, so a usage error is
# exit 2 with a message about the flags, never "no such image: --release". The behaviour behind the
# flags is scripts/ci/test-image-release-mode.sh.
usage_about() { # usage_about DESC SCRIPT ARGS... : exit 2 and a usage line that names --release, not an image error
  local desc="$1" script="$2"; shift 2
  local out rc
  out="$(bash "scripts/ci/$script.sh" "$@" 2>&1)"; rc=$?
  if [ "$rc" -eq 2 ] && printf '%s' "$out" | grep -qiE 'usage.*--release' && ! printf '%s' "$out" | grep -qE 'no such image|docker not found'; then ok "$desc"
  else bad "$desc (rc=$rc: $(printf '%s' "$out" | head -1))"; fi
}
usage_about "image-structure --release without an image is a usage error" image-structure --release
usage_about "image-boot-smoke --release without a flavour is a usage error" image-boot-smoke --release
usage_about "image-boot-smoke --release with an unknown flavour is a usage error" image-boot-smoke --release both --version 0.1.0 --commit 0123456789abcdef0123456789abcdef01234567 --js-sha "$(printf '0%.0s' $(seq 64))" --py-sha "$(printf '0%.0s' $(seq 64))" restactd:x
usage_about "image-boot-smoke --release without the expectation flags is a usage error" image-boot-smoke --release slim restactd:x
[ -x scripts/ci/test-image-release-mode.sh ] && ok "scripts/ci/test-image-release-mode.sh exists" || bad "scripts/ci/test-image-release-mode.sh is missing"
grep -q 'test-image-release-mode.sh' Makefile && ok "the Makefile runs test-image-release-mode.sh" || bad "no Makefile target runs scripts/ci/test-image-release-mode.sh"

# docker.yml is the dispatch-only dev validation (restact#485 T11): no push trigger, no image push,
# both image checks on the build, routed to arc-restact with the guard.
dispatch_only "$W" 2>/dev/null && ok "docker.yml is workflow_dispatch only and never pushes" || bad "docker.yml has a push/tag/pull_request trigger or pushes an image"
routed_ok "$W" 2>/dev/null && ok "docker.yml runs on the routed arc-restact expression with the guard first" || bad "docker.yml is not routed to arc-restact with the guard first"

# Negatives: each mutation must really change the file (else the case is vacuous), and the same
# predicates must reject it.
mutant() { # name sed-expr
  sed "$2" "$W" > "$tmp/$1.yml"
  cmp -s "$W" "$tmp/$1.yml" && { bad "mutant $1 did not change the workflow (vacuous case)"; return 1; }
  return 0
}
if mutant no-smoke '/scripts\/ci\/image-boot-smoke.sh/d'; then
  [ "$(runs_count "$tmp/no-smoke.yml" image-boot-smoke)" -lt 1 ] && ok "a workflow missing the boot smoke step is rejected" \
    || bad "a workflow missing the boot smoke step was accepted"
fi
if mutant no-structure '/scripts\/ci\/image-structure.sh/d'; then
  [ "$(runs_count "$tmp/no-structure.yml" image-structure)" -lt 1 ] && ok "a workflow missing the structure step is rejected" \
    || bad "a workflow missing the structure step was accepted"
fi
if mutant tag-trigger 's/^  workflow_dispatch:$/  push:\n    tags: ["v*"]\n  workflow_dispatch:/'; then
  dispatch_only "$tmp/tag-trigger.yml" 2>/dev/null && bad "a workflow with a tag push trigger was accepted" \
    || ok "a workflow with a tag push trigger is rejected"
fi
if mutant docker-push 's/^      - run: scripts\/ci\/image-structure.sh \(.*\)$/      - run: docker push ghcr.io\/x\/y:z\n      - run: scripts\/ci\/image-structure.sh \1/'; then
  dispatch_only "$tmp/docker-push.yml" 2>/dev/null && bad "a workflow that runs docker push was accepted" \
    || ok "a workflow that runs docker push is rejected"
fi
if mutant guard-no-api 's/gh api "repos\/\$GITHUB_REPOSITORY" --jq .private/echo true/'; then
  routed_ok "$tmp/guard-no-api.yml" 2>/dev/null && bad "a refusal step that never asks the API was accepted" \
    || ok "a refusal step that never asks the API is rejected"
fi
if mutant hosted-literal "s/runs-on: \${{ github.event.repository.private == true \&\& 'arc-restact' || 'ubuntu-latest' }}/runs-on: ubuntu-latest/"; then
  routed_ok "$tmp/hosted-literal.yml" 2>/dev/null && bad "a hosted-literal runner was accepted" \
    || ok "a hosted-literal runner is rejected"
fi
exit "$fail"
