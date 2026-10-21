#!/usr/bin/env bash
# Static check (restact#478 follow-up, restact#523): the Docker release path hands the tag, with its
# `v` stripped, to the build as RESTACT_RELEASE_VERSION, and ONLY on a `v*` tag build, so a
# `make docker-build` or workflow_dispatch image prints `dev`. Reads the workflow and Dockerfile; no Docker.
set -u
cd "$(dirname "$0")/../.." || exit 2
fail=0
ok()  { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
W=${RESTACT_TEST_WORKFLOW:-.github/workflows/docker.yml}
D=Dockerfile

# Every `docker/build-push-action` step (default and -pg variant) must pass the variable.
steps=$(grep -c 'docker/build-push-action' "$W")
[ "$steps" -ge 2 ] && ok "workflow has $steps build steps" || bad "expected >= 2 build-push steps, found $steps"

# Each build-arg line is exactly the output of the `release` step, one per build step.
want='RESTACT_RELEASE_VERSION=${{ steps.release.outputs.version }}'
passes=0
while IFS= read -r line; do
  passes=$((passes + 1))
  t="${line#"${line%%[![:space:]]*}"}"
  [ "$t" = "$want" ] && ok "build-arg is the release step output" || bad "build-arg must be exactly $want, found: $t"
done < <(grep 'RESTACT_RELEASE_VERSION=' "$W")
[ "$passes" -ge "$steps" ] && ok "every build step passes RESTACT_RELEASE_VERSION ($passes)" \
  || bad "RESTACT_RELEASE_VERSION passed $passes times for $steps build steps"

# The `id: release` step: before the metadata and build steps, tag-only, strips the v, refuses a bad tag.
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
  first=$(grep -nE 'docker/metadata-action|docker/build-push-action' "$W" | head -1 | cut -d: -f1)
  [ "$rline" -lt "$first" ] && ok "release step precedes the metadata and build steps" || bad "release step (line $rline) must come before line $first"
  ifline=$(printf '%s\n' "$blk" | grep -E '^\s*if:' || true)
  case "$ifline" in *"github.ref_type == 'tag'"*) ok "release step is conditioned on a tag" ;; *) bad "release step if: lacks github.ref_type == 'tag': $ifline" ;; esac
  printf '%s\n' "$blk" | grep -qF '${GITHUB_REF_NAME#v}' && ok "release step strips the v with \${GITHUB_REF_NAME#v}" || bad "release step does not strip with \${GITHUB_REF_NAME#v}"
  printf '%s\n' "$blk" | grep -qE 'exit 1' && ok "release step exits non-zero on a bad tag" || bad "release step has no failing exit"
  printf '%s\n' "$blk" | grep -qE '\[ -n "\$v" \]|-z "\$v"' && ok "release step rejects an empty version" || bad "release step does not test for an empty version"
  printf '%s\n' "$blk" | grep -qE '"\$v" != "\$GITHUB_REF_NAME"|"\$GITHUB_REF_NAME" != "\$v"|\$\{GITHUB_REF_NAME#v\}.*!=|GITHUB_REF_NAME.*==.*v\*|\[\[ .*GITHUB_REF_NAME.* == v' \
    && ok "release step requires the v prefix" || bad "release step does not check that the tag starts with v"
  printf '%s\n' "$blk" | grep -qF 'GITHUB_OUTPUT' && ok "release step writes version to GITHUB_OUTPUT" || bad "release step does not write GITHUB_OUTPUT"
fi
grep -q 'RESTACT_RELEASE_VERSION=.*github\.sha' "$W" && bad "RESTACT_RELEASE_VERSION must not be derived from the sha"

# Every function called inside ${{ }} in any workflow must be one GitHub documents.
allowed=" always cancelled success failure contains startswith endswith format join tojson fromjson hashfiles case "
while IFS= read -r f; do
  while IFS= read -r fn; do
    [ -z "$fn" ] && continue
    lc=$(printf '%s' "$fn" | tr 'A-Z' 'a-z')
    case "$allowed" in *" $lc "*) ;; *) bad "$f: unknown expression function $fn()" ;; esac
  done < <(python3 -I - "$f" <<'PY'
import re, sys
t = open(sys.argv[1]).read()
for e in re.findall(r"\$\{\{(.*?)\}\}", t, re.S):
    e = re.sub(r"'[^']*'", "''", e)
    for m in re.findall(r"([A-Za-z_][A-Za-z0-9_-]*)\s*\(", e):
        print(m)
PY
)
done < <({ ls .github/workflows/*.yml | grep -v '/docker\.yml$'; echo "$W"; })
[ "$fail" -eq 0 ] && ok "all expression functions are documented ones"

# The Dockerfile accepts the arg and the cargo build sees it.
grep -Eq '^ARG RESTACT_RELEASE_VERSION' "$D" && ok "Dockerfile declares ARG RESTACT_RELEASE_VERSION" || bad "Dockerfile has no ARG RESTACT_RELEASE_VERSION"
grep -Eq 'RESTACT_RELEASE_VERSION=("?\$\{?RESTACT_RELEASE_VERSION|\$RESTACT_RELEASE_VERSION)' "$D" \
  && ok "Dockerfile passes it to the cargo build" || bad "Dockerfile does not pass RESTACT_RELEASE_VERSION to cargo build"

exit "$fail"
