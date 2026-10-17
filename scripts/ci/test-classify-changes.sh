#!/usr/bin/env bash
# Self-test for classify-changes.sh: sample path lists -> expected answer. Run by `make ci-static`
# and CI's `static` job.
set -u
cd "$(dirname "$0")"
fail=0
check() { # expected, then the paths (printf'd one per line; none = empty stdin)
  local want="$1"; shift
  local got
  if [ "$#" -eq 0 ]; then got="$(printf '' | ./classify-changes.sh)"; else got="$(printf '%s\n' "$@" | ./classify-changes.sh)"; fi
  if [ "$got" = "heavy=$want" ]; then echo "ok   heavy=$want  <- $*"; else echo "FAIL want heavy=$want got '$got' <- $*"; fail=1; fi
}
check false docs/http-api.md
check false docs/design/canvas/Main.dc.html docs/images/restact-mark.svg
check false spec/decisions/0114-x.md spec/decisions/README.md
check false README.md CLAUDE.md DEFERRED.md
check false .claude/HANDOFF.md .claude/skills/verify-green/SKILL.md LICENSE LICENSE-MIT
check false docs/a.md README.md spec/decisions/0001-x.md
check true  host/src/lib.rs
check true  docs/a.md host/src/lib.rs
check true  README.md Makefile
check true  mcp/src/guide/authoring-core.md
check true  plugins/restact-client/skills/x/SKILL.md
check true  openapi/x-restact-extension.schema.json
check true  site/play.js
check true  wit/world.wit
check true  .github/workflows/ci.yml
check true  scripts/ci/classify-changes.sh
check true  Cargo.lock
check true  LICENSEfoo/src/x.rs
check true  somedir/README.md
check true  docs.md/x.rs
check true  docs
check true                       # empty change set
check true  ''                   # a blank line
check true  ''  docs/a.md
exit "$fail"
