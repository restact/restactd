#!/usr/bin/env bash
# Self-test for classify-changes.sh: sample path lists -> expected answer. Run by `make ci-static`
# and CI's `static` job.
set -u
cd "$(dirname "$0")" || exit 2
fail=0
check() { # expected, then the paths (printf'd one per line; none = empty stdin)
  local want="$1"; shift
  local got
  if [ "$#" -eq 0 ]; then got="$(printf '' | ./classify-changes.sh)"; else got="$(printf '%s\n' "$@" | ./classify-changes.sh)"; fi
  if [ "$got" = "heavy=$want" ]; then echo "ok   heavy=$want  <- $*"; else echo "FAIL want heavy=$want got '$got' <- $*"; fail=1; fi
}
check false docs/design/canvas/Main.dc.html docs/images/restact-mark.svg
check false README.md CLAUDE.md
check false .claude/HANDOFF.md .claude/skills/verify-green/SKILL.md LICENSE LICENSE-MIT
check true  docs/guides/rust.md
check true  docs/operate/metrics.json
check true  docs/operate/observability.md
check false docs/operate/storage.md
check false docs/x/a.md README.md spec/decisions/0001-x.md
check false docs/design/restact-brand-board.html docs/images/restact-mark.svg docs/notes/x.md
check false docs/architecture/subsystems/http-surface.md
check false spec/decisions/0114-x.md LICENSE.txt
check false 'docs/design/café.md'
check false docs/http-api.md
check false docs/README.md
check false docs/architecture.md
check false spec/decisions/README.md
check true  docs/data.json
check true  docs/x.mdx
check true  spec/decisions/0100-observability-tracing-otlp.md
check true  spec/decisions/sub/0001-x.md
check true  spec/other.md
check true  .claude-plugin/marketplace.json
check true  '"docs/design/caf\303\251.md"'
check false docs-site/package.json
check false docs-site/src/content/docs/index.mdx docs-site/scripts/fixtures/gen-c4/full/host/src/lib.rs
check false docs-site/scripts/gen-c4.mjs docs-site/content.manifest.json README.md
check false SECURITY.md
check true  docs-site/scripts/gen-c4.mjs host/src/lib.rs
check true  docs-site
check true  docs-sitex/a.js
check true  host/src/lib.rs
check true  examples/wasm-runner/src/lib.rs
check true  examples/wasm-runner/harness/Cargo.toml
check true  wit/world.wit
check true  host/Cargo.toml
check true  scripts/check-unsafe.sh
check true  cli/src/main.rs cli/build.rs
check true  docs/x/a.md host/src/lib.rs
check true  README.md Makefile
check true  cli/src/mcp/guide/authoring-core.md
check true  plugins/restact-client/skills/x/SKILL.md
check true  openapi/x-restact-extension.schema.json
check true  examples/playground/play.js
check true  wit/world.wit
check true  .github/workflows/ci.yml
# restact#485: the release tooling is exercised by its own static tests (make release-static) and the
# release path runs no heavy CI job, so changes to it alone skip the heavy gates. Everything near it
# that is NOT release tooling (a sibling directory, a prefix collision, the other workflows) stays heavy.
check false scripts/release/preflight.sh
check false scripts/release/lib/x.sh scripts/release/fixtures/release.good.yml
check false release/image.Dockerfile release/versions.env
check false .github/workflows/release.yml
check false scripts/install.sh scripts/install-test.sh
check false scripts/release/preflight.sh .github/workflows/release.yml release/image.Dockerfile scripts/install.sh scripts/install-test.sh
check true  scripts/release/preflight.sh host/src/lib.rs
# package-check*.sh is run by the HEAVY lint-test job (make package-check, package-check-test: they need its warm CARGO_HOME),
# so a change to it must not skip the heavy gates (restact#485 PR-3 review I1).
check true  scripts/release/package-check.sh
check true  scripts/release/package-check-test.sh
check true  scripts/release/package-check-test.sh scripts/release/preflight.sh
check true  .github/workflows/release.yml .github/workflows/ci.yml
check true  .github/workflows/docker.yml
check true  scripts/releasex/a.sh
check true  releasex/image.Dockerfile
check true  scripts/release     # a bare path named release is not a file under it
check true  release             # likewise
check true  scripts/installer.sh
check true  scripts/install.sh.bak
check true  scripts/ci/release.sh
check true  scripts/ci/image-boot-smoke.sh
check true  Dockerfile
check true  .github/actions/release-build/action.yml
check true  scripts/ci/classify-changes.sh
check true  Cargo.lock
check true  LICENSEfoo/src/x.rs
check true  somedir/README.md
check true  docs.md/x.rs
check false docs/x.md
check true  docs     # a bare path named docs is not a doc page, so it stays heavy
check true                       # empty change set
check true  ''                   # a blank line
check true  ''  docs/x/a.md

# classify-event.sh against a scratch repo: event / diff-failure / SHA handling.
T="$(mktemp -d "${TMPDIR:-/tmp}/test-classify-changes.XXXXXX")"; trap 'rm -rf "$T"' EXIT
here="$PWD"
( cd "$T" && git init -q . && git config user.email t@t && git config user.name t \
  && mkdir -p docs/x host && echo a >docs/x/a.md && echo r >host/r.rs && git add -A && git commit -qm base ) >/dev/null
base="$(git -C "$T" rev-parse HEAD)"
( cd "$T" && echo b >>docs/x/a.md && git commit -qam docs ) >/dev/null; docs="$(git -C "$T" rev-parse HEAD)"
( cd "$T" && echo b >>host/r.rs && git commit -qam code ) >/dev/null; code="$(git -C "$T" rev-parse HEAD)"
ev() { local want="$1"; shift; local got; got="$(cd "$T" && "$here/classify-event.sh" "$@" 2>/dev/null | sed -n "/^heavy=/p")"   # the gate outputs are test-classify-jobs.sh's
  if [ "$got" = "heavy=$want" ]; then echo "ok   event heavy=$want <- $*"; else echo "FAIL event want $want got '$got' <- $*"; fail=1; fi; }
ev true  push "$base" "$docs"
ev true  workflow_dispatch "" ""
ev true  pull_request "" "" "" "" main
ev false pull_request "$base" "$docs" "" "" main
ev true  pull_request "$base" "$code" "" "" main
ev true  pull_request deadbeefdeadbeef "$docs" "" "" main
( cd "$T" && git checkout -q -b rel "$base" && mkdir -p scripts/release .github/workflows \
  && echo p >scripts/release/preflight.sh && echo w >.github/workflows/release.yml && git add -A && git commit -qm release ) >/dev/null
rel="$(git -C "$T" rev-parse HEAD)"
ev false pull_request "$base" "$rel" "" "" main   # a commit touching only release tooling skips the heavy gates
# restact#675: a push to refs/heads/main is classified over last-green..HEAD (5th argument = ref).
M=refs/heads/main
ev false push "$base" "$docs" "" "$M"
ev true  push "$base" "$code" "" "$M"
ev true  push 0000000000000000000000000000000000000000 "$docs" "" "$M"
ev true  push deadbeefdeadbeef "$docs" "" "$M"
( cd "$T" && git checkout -q -b side "$base" && echo s >>docs/x/a.md && git commit -qam side && git checkout -q - ) >/dev/null
ev true  push "$(git -C "$T" rev-parse side)" "$docs" "" "$M"   # not an ancestor
ev true  push "$base" "$docs" "" refs/heads/other
ev true  workflow_dispatch "$base" "$docs" "" "$M"
exit "$fail"
