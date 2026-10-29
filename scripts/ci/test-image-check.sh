#!/usr/bin/env bash
# Static self-test for the image scripts (restact#525): no Docker needed.
#   - each script refuses a missing or empty IMAGE with exit 2 (usage, not a verdict);
#   - docker.yml runs both scripts on the build-only path and on the tag path;
#   - negatives: a workflow missing a script step, or guarding a step to the wrong event, is rejected;
#   - `make image-check` runs both.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
W=${RESTACT_TEST_WORKFLOW:-.github/workflows/docker.yml}
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# runs_count FILE SCRIPT: how many times the workflow runs scripts/ci/SCRIPT.sh.
runs_count() { grep -c "scripts/ci/$2.sh" "$1"; }
# guards_ok FILE: the tag-path step is guarded to tags and the build-only step to non-tags.
guards_ok() {
  python3 -I - "$1" <<'PY'
import re, sys
t = open(sys.argv[1]).read()
steps = re.split(r'\n      - name: ', t)
tag = [s for s in steps if 'image-structure.sh "$img"' in s]
bo = [s for s in steps if 'image-structure.sh restactd-check:default' in s]
assert len(tag) == 1 and len(bo) == 1
assert "github.ref_type == 'tag' }}" in tag[0] and '!(' not in tag[0].split('run:')[0]
assert '!(github.event_name' in bo[0].split('run:')[0]
PY
}

# pg_ok FILE: the build-only path checks the structure of the loaded pg image.
pg_ok() { grep -q 'scripts/ci/image-structure.sh restactd-check:pg' "$1"; }
# pull_ok FILE: the tag-path structure/boot step pulls the pushed image before it checks it.
pull_ok() {
  python3 -I - "$1" <<'PY'
import re, sys
t = open(sys.argv[1]).read()
steps = re.split(r'\n      - name: ', t)
tag = [s for s in steps if 'image-structure.sh "$img"' in s]
assert len(tag) == 1
run = tag[0].split('run:', 1)[1]
p = run.find('docker pull "$img"')
assert p >= 0
assert p < run.find('image-structure.sh "$img"') and p < run.find('image-boot-smoke.sh "$img"')
PY
}
# pushed_pg_ok FILE: a tag-guarded step runs image-structure on the pushed -pg image too.
pushed_pg_ok() {
  python3 -I - "$1" <<'PY'
import re, sys
t = open(sys.argv[1]).read()
steps = re.split(r'\n      - name: ', t)
tag = [s for s in steps if "github.ref_type == 'tag' }}" in s.split('run:')[0] and 'image-structure.sh' in s]
assert tag and any('-pg' in s.split('run:', 1)[1] for s in tag)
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
  [ "$n" -ge 2 ] && ok "docker.yml runs $s on both the build-only and the tag path ($n)" || bad "docker.yml runs $s $n times, want >= 2 (build-only + tag)"
  grep -q "scripts/ci/$s.sh" Makefile && ok "Makefile runs $s" || bad "Makefile does not run $s"
done

guards_ok "$W" && ok "the two steps are guarded to the right event" || bad "step guards are wrong"

# Negatives: a workflow that drops a script step, or guards a step to the wrong event, must be rejected
# by the same predicates. Each mutation must really change the file, or the case is vacuous.
mutant() { # name sed-expr
  sed "$2" "$W" > "$tmp/$1.yml"
  cmp -s "$W" "$tmp/$1.yml" && { bad "mutant $1 did not change the workflow (vacuous case)"; return 1; }
  return 0
}
if mutant no-smoke '/scripts\/ci\/image-boot-smoke.sh "\$img"/d'; then
  [ "$(runs_count "$tmp/no-smoke.yml" image-boot-smoke)" -lt 2 ] && ok "a workflow missing the tag-path smoke step is rejected" \
    || bad "a workflow missing the tag-path smoke step was accepted"
fi
if mutant no-structure '/scripts\/ci\/image-structure.sh restactd-check:default/d'; then
  guards_ok "$tmp/no-structure.yml" 2>/dev/null && bad "a workflow missing the build-only structure step was accepted" \
    || ok "a workflow missing the build-only structure step is rejected"
fi
if mutant tag-guard-wrong "s/if: \${{ github.event_name == 'push' \&\& github.ref_type == 'tag' }}/if: \${{ github.event_name == 'push' }}/"; then
  guards_ok "$tmp/tag-guard-wrong.yml" 2>/dev/null && bad "a tag-path step guarded to every push was accepted" \
    || ok "a tag-path step with a wrong event guard is rejected"
fi
if mutant bo-guard-wrong "s/if: \${{ !(github.event_name == 'push' \&\& github.ref_type == 'tag') }}/if: \${{ true }}/"; then
  guards_ok "$tmp/bo-guard-wrong.yml" 2>/dev/null && bad "an unguarded build-only step was accepted" \
    || ok "a build-only step with a wrong event guard is rejected"
fi
pg_ok "$W" && ok "docker.yml checks the structure of restactd-check:pg" || bad "docker.yml does not run image-structure.sh restactd-check:pg"
if mutant no-pg-structure '/scripts\/ci\/image-structure.sh restactd-check:pg/d'; then
  pg_ok "$tmp/no-pg-structure.yml" && bad "a workflow missing the pg structure step was accepted" \
    || ok "a workflow missing the pg structure step is rejected"
fi

pull_ok "$W" 2>/dev/null && ok "the tag path pulls the pushed image before its structure and boot checks" \
  || bad "the tag path does not pull the pushed image before image-structure and image-boot-smoke"
if mutant no-pull '/docker pull "\$img"/d'; then
  pull_ok "$tmp/no-pull.yml" 2>/dev/null && bad "a tag path that never pulls the pushed image was accepted" \
    || ok "a tag path that never pulls the pushed image is rejected"
fi

pushed_pg_ok "$W" 2>/dev/null && ok "the tag path runs image-structure on the pushed pg image" \
  || bad "the tag path never runs image-structure.sh on the pushed -pg image"
exit "$fail"
