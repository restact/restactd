#!/usr/bin/env bash
# Check the actual make plans offline. -B includes the frozen install even on a warm checkout.
set -euo pipefail
cd "$(dirname "$0")/../.."
plan() {
  env -u MAKEFLAGS -u MFLAGS -u MAKELEVEL make -sBn DOCS_SITE_IN_IMAGE= C4_EXPORT=run "$@"
}
fail() { echo "FAIL - $1" >&2; exit 1; }

drift=$(plan check-c4)
[[ "$drift" == 'node docs-site/scripts/gen-c4.mjs --check' ]] || fail "check-c4 must run with Node alone"
[[ "$(plan c4-gen)" == 'node docs-site/scripts/gen-c4.mjs --out docs/architecture/c4/workspace.c4' ]] || fail "c4-gen writes the wrong model"

for command in validate export local; do
  recipe=$(plan "c4-$command" C4_LOCAL_PORT=9290)
  case "$command" in
    local) run='exec likec4 start ../docs/architecture/c4 --listen 127.0.0.1 --port 9290' ;;
    *) run="run c4:$command" ;;
  esac
  [[ "$recipe" == *'pnpm install --frozen-lockfile'*"cd docs-site && pnpm $run"* ]] || fail "c4-$command must use the locked LikeC4 installation"
  [[ "$recipe" != *docker* && "$recipe" != *playwright* ]] || fail "c4-$command needs a container or browser"
done

gate=$(plan docs-site-check DOCS_SITE_IN_IMAGE=1)
[[ "$gate" == *"$drift"*'pnpm run c4:validate'*'pnpm run c4:export'*'pnpm run sync'*'docker run'*'npm run build'* ]] || fail "check drift, validate, export and sync before the image build"
[[ "$(grep -c 'pnpm run c4:export' <<< "$gate")" == 1 ]] || fail "docs-site-check exports more than once"
dev=$(plan docs-site-dev)
[[ "$dev" == *'pnpm run c4:export'*'pnpm run sync'*'pnpm run dev'* && "$dev" != *docker* ]] || fail "local preview must export and sync without Docker"
skip=$(plan docs-site-sync C4_EXPORT=skip)
[[ "$skip" == *'--c4-missing placeholder'* && "$skip" != *'pnpm run c4:export'* ]] || fail "placeholder mode must skip export"
echo "ok - C4 drift, locked LikeC4 recipes and docs build order"
