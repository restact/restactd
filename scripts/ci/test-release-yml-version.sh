#!/usr/bin/env bash
# Static check (restact#638, after restact#523): release.yml hands the tag, with its `v` stripped, to
# the `restact` build as RESTACT_RELEASE_VERSION, and ONLY on a `v*` tag build, so a workflow_dispatch
# build prints `dev` and a release prints its version (and runs cli/build.rs's tag/crate guard).
# Shaped like docker.yml's `id: release` step. Reads the workflow; no cargo, no Docker.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
W=${RESTACT_TEST_WORKFLOW:-.github/workflows/release.yml}

# Each cargo build of the client binary must see the variable, exactly as the release step's output.
builds=$(grep -cE 'cargo build .*-p restact( |$)' "$W")
[ "$builds" -ge 1 ] && ok "workflow has $builds restact build step(s)" || bad "no 'cargo build ... -p restact' step in $W"
want='RESTACT_RELEASE_VERSION: ${{ steps.release.outputs.version }}'
passes=0
while IFS= read -r line; do
  passes=$((passes + 1))
  t="${line#"${line%%[![:space:]]*}"}"
  [ "$t" = "$want" ] && ok "env is the release step output" || bad "env must be exactly $want, found: $t"
done < <(grep 'RESTACT_RELEASE_VERSION' "$W")
[ "$passes" -ge "$builds" ] && [ "$passes" -ge 1 ] && ok "every build step sets RESTACT_RELEASE_VERSION ($passes)" \
  || bad "RESTACT_RELEASE_VERSION set $passes times for $builds build steps"

# The `id: release` step: before the build, tag-only, strips the v, refuses a bad tag.
blk=$(python3 -I - "$W" <<'PY'
import re, sys
lines = open(sys.argv[1]).read().split("\n")
for i, l in enumerate(lines):
    if re.match(r"\s*id:\s*release\s*$", l):
        j = i
        while j > 0 and not re.match(r"\s*-\s", lines[j]):
            j -= 1
        ind = len(lines[j]) - len(lines[j].lstrip())
        k = i + 1
        while k < len(lines) and not (lines[k].strip() and len(lines[k]) - len(lines[k].lstrip()) <= ind and lines[k].lstrip().startswith("-")) and not (lines[k].strip() and len(lines[k]) - len(lines[k].lstrip()) < ind):
            k += 1
        print("\n".join(lines[j:k]))
        print("@@LINE=%d" % (j + 1))
        break
PY
)
if [ -z "$blk" ]; then
  bad "no step with 'id: release'"
else
  rline=${blk##*@@LINE=}; blk=${blk%@@LINE=*}
  first=$(grep -nE 'cargo build .*-p restact( |$)' "$W" | head -1 | cut -d: -f1)
  [ -n "$first" ] && [ "$rline" -lt "$first" ] && ok "release step precedes the build step" || bad "release step (line $rline) must come before the build (line ${first:-none})"
  ifline=$(printf '%s\n' "$blk" | grep -E '^\s*if:' || true)
  case "$ifline" in *"github.ref_type == 'tag'"*) ok "release step is conditioned on a tag" ;; *) bad "release step if: lacks github.ref_type == 'tag': $ifline" ;; esac
  printf '%s\n' "$blk" | grep -qF '${GITHUB_REF_NAME#v}' && ok "release step strips the v with \${GITHUB_REF_NAME#v}" || bad "release step does not strip with \${GITHUB_REF_NAME#v}"
  printf '%s\n' "$blk" | grep -qE 'exit 1' && ok "release step exits non-zero on a bad tag" || bad "release step has no failing exit"
  printf '%s\n' "$blk" | grep -qE '\[ -n "\$v" \]|-z "\$v"' && ok "release step rejects an empty version" || bad "release step does not test for an empty version"
  printf '%s\n' "$blk" | grep -qE '"\$v" != "\$GITHUB_REF_NAME"|"\$GITHUB_REF_NAME" != "\$v"' \
    && ok "release step requires the v prefix" || bad "release step does not check that the tag starts with v"
  printf '%s\n' "$blk" | grep -qF 'GITHUB_OUTPUT' && ok "release step writes version to GITHUB_OUTPUT" || bad "release step does not write GITHUB_OUTPUT"
fi
grep -q 'RESTACT_RELEASE_VERSION.*github\.sha' "$W" && bad "RESTACT_RELEASE_VERSION must not be derived from the sha"

# checksums.txt must list bare file names: plugins/tools/update-restact-pins.sh matches the name exactly,
# so a `./name` entry would read as a missing asset.
sumline=$(grep -E '^\s*run:\s*sha256sum ' "$W" || true)
case "$sumline" in
  *"sha256sum -- *.tar.gz > checksums.txt"*) ok "checksums step writes bare names (sha256sum -- *.tar.gz)" ;;
  *) bad "checksums step must be 'sha256sum -- *.tar.gz > checksums.txt' (no ./ prefix), found: $sumline" ;;
esac
# A tag build restores no cache, so a main-scope entry cannot reach the released binary.
grep -qiE 'rust-cache|actions/cache' "$W" && bad "release.yml must not restore a cache (rust-cache / actions/cache)" || ok "release.yml restores no cache"

exit "$fail"
