#!/usr/bin/env bash
# Static self-test for the image scripts (restact#525): no Docker needed.
#   - each script refuses a missing or empty IMAGE with exit 2 (usage, not a verdict);
#   - docker.yml runs both scripts on the build-only path and on the tag path;
#   - `make image-check` runs both.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
W=${RESTACT_TEST_WORKFLOW:-.github/workflows/docker.yml}

for s in image-structure image-boot-smoke; do
  f=scripts/ci/$s.sh
  [ -x "$f" ] || { bad "$f is missing or not executable"; continue; }
  bash "$f" >/dev/null 2>&1; rc=$?
  [ "$rc" -eq 2 ] && ok "$s with no IMAGE exits 2" || bad "$s with no IMAGE exited $rc, want 2"
  bash "$f" '' >/dev/null 2>&1; rc=$?
  [ "$rc" -eq 2 ] && ok "$s with an empty IMAGE exits 2" || bad "$s with an empty IMAGE exited $rc, want 2"
  n=$(grep -c "scripts/ci/$s.sh" "$W")
  [ "$n" -ge 2 ] && ok "docker.yml runs $s on both the build-only and the tag path ($n)" || bad "docker.yml runs $s $n times, want >= 2 (build-only + tag)"
  grep -q "scripts/ci/$s.sh" Makefile && ok "Makefile runs $s" || bad "Makefile does not run $s"
done

# The tag-path step must be guarded to tags and the build-only step to non-tags.
python3 -I - "$W" <<'PY' && ok "the two steps are guarded to the right event" || bad "step guards are wrong"
import re, sys
t = open(sys.argv[1]).read()
steps = re.split(r'\n      - name: ', t)
tag = [s for s in steps if 'image-structure.sh "$img"' in s]
bo = [s for s in steps if 'image-structure.sh restactd-check:default' in s]
assert len(tag) == 1 and len(bo) == 1
assert "github.ref_type == 'tag' }}" in tag[0] and '!(' not in tag[0].split('run:')[0]
assert '!(github.event_name' in bo[0].split('run:')[0]
PY
exit "$fail"
