#!/usr/bin/env bash
# classify-changes.sh — decide whether a change set needs the heavy CI jobs (restact#365).
#
# stdin : changed paths, one per line, repo-relative (e.g. `git diff --name-only --no-renames`).
# stdout: `heavy=true` or `heavy=false` (a single line; CI appends it to $GITHUB_OUTPUT).
#
# `heavy=false` ONLY when there is at least one path AND every path is on the skip-list below.
# Anything else — an unknown path, an empty list, a blank line — is `heavy=true`: a mistake here
# must cost minutes, never a silently skipped gate.
#
# Skip-list. Evidence, from an rg sweep of host/, conformance/, cli/, scripts/, plugins/tools,
# sdk/, examples/ and the Makefile for readers of each path (2026-10-17):
#   docs/<subdir>/**    skippable, except docs/guides/rust.md, whose code blocks make check-rust-snippets compiles,
#                       and docs/operate/metrics.json and observability.md, which the host's tests compare with
#                       the code. Nothing else opens a docs subdirectory: docs/restact-seed.json lists a fixed set of
#                       top-level pages, and no test or script names docs/design, images,
#                       notes or architecture/subsystems (the only hits are comments and the rebrand excludes).
#   spec/decisions/NNNN-*.md   skippable EXCEPT 0100-observability-tracing-otlp.md, which
#                       host/tests/adr0100_c9_table.rs parses. No other test, script or crate opens
#                       an ADR; scripts/adr-index.py and test-adr-index.sh read them all, but only in
#                       the always-running `static` job.
#   .claude/**          skippable. Nothing reads it except check-old-name (`static`).
#                       `.claude-plugin/` is a different directory and stays heavy.
#   docs-site/**        skippable (2026-10-18). The public docs site (Astro, pnpm, its own workflow
#                       .github/workflows/docs-site.yml) is outside the Cargo workspace; an rg sweep of
#                       host/, conformance/, cli/, scripts/, plugins/, sdk/, examples/ and
#                       .github/ finds no heavy job that names docs-site/ (the Makefile's own `##@ Docs
#                       site` block and the docs-site workflow are its only readers). A bare `docs-site`
#                       path and `docs-sitex/` stay heavy.
#   top-level *.md, LICENSE, LICENSE.*, LICENSE-*   skippable. No include_str!, read_to_string, cat or
#                       fixture path names a root-level markdown file.
#   docs/*.md          skippable. Every suite host seeds scripts/fixtures/docs (scripts/lib/test-host.sh
#                       exports RESTACT_SEED_DIRS; the few suites that do not source it set it themselves)
#                       and the site disclosure test serves a fixture tree, so no heavy job reads live
#                       prose (restact#372). A rename or removal of a page the docs bundle seeds
#                       (docs/restact-seed.json), or a heading that drifts from its manifest title, is caught by
#                       `make check-seeded-docs` in the always-running static job.
#                       Only .md files: any other top-level docs/
#                       file stays heavy.
#   spec/decisions/README.md   skippable, same reason.
#   scripts/release/**, release/**, scripts/install.sh, scripts/install-test.sh,
#   .github/workflows/release.yml   skippable (restact#485). The release path builds and boots no heavy-job
#                       input: these files are read only by the release workflow and by the scripts/release
#                       *-test.sh fixture tests (`make release-static`, in the always-running `static` job).
#                       An rg sweep of host/, conformance/, cli/, sdk/, examples/, plugins/ and the
#                       other scripts/ finds no reader (2026-10-29); the Makefile and ci.yml name them, and
#                       both stay heavy. A release-only fix therefore runs light. The root Dockerfile's runners
#                       stage also reads release/versions.env and scripts/release/runners-inner.sh (restact#795), but
#                       no heavy job builds that image (docker.yml is dispatch-only). A sibling (`scripts/releasex/`,
#                       `scripts/installer.sh`, `scripts/ci/release.sh`), the other workflows and
#                       .github/actions/release-build/ stay heavy.
# Deliberately HEAVY, because a heavy job reads them:
#   scripts/release/package-check.sh, package-check-test.sh   the heavy lint-test job runs `make package-check` and
#                                                            `make package-check-test` (a warm CARGO_HOME), which `make release-static` skips
#   spec/decisions/0100-observability-tracing-otlp.md   the adr0100_c9_table test reads it
#   cli/**/*.md         cli/src/mcp/guide.rs include_str!s its guide
# and plugins/**, openapi/**, wit/**, .github/**, scripts/**, Makefile, Cargo.*, sources.
# The wasm-runner job is gated by classify-jobs.sh's `wasm_runner`; a path it names that is not nested (Makefile,
# Cargo.lock, rust-toolchain.toml) is not skippable either, so it stays heavy here.
set -eu

skippable() {
  case "$1" in
    \"*) return 1 ;;                                       # a git-quoted path: unusual, so heavy
    spec/decisions/0100-observability-tracing-otlp.md) return 1 ;;
    spec/decisions/[0-9][0-9][0-9][0-9]-*.md) case "${1#spec/decisions/}" in */*) return 1 ;; *) return 0 ;; esac ;;
    docs/guides/rust.md) return 1 ;;                          # compiled by make check-rust-snippets (lint-test)
    docs/operate/metrics.json|docs/operate/observability.md) return 1 ;;   # compared with the code by the lib tests
    docs/*/*|.claude/*|docs-site/*) return 0 ;;             # docs/<subdir>/...
    scripts/release/package-check*) return 1 ;;               # run by the heavy lint-test job (make package-check, package-check-test)
    scripts/release/?*|release/?*|scripts/install.sh|scripts/install-test.sh|.github/workflows/release.yml) return 0 ;;   # restact#485
    docs/*.md|spec/decisions/README.md) return 0 ;;
    */*) return 1 ;;                                       # any other nested path is heavy
    *.md|LICENSE|LICENSE.*|LICENSE-*) return 0 ;;          # top-level files only (no '/')
  esac
  return 1
}

seen=0
while IFS= read -r p || [ -n "$p" ]; do
  seen=1
  if ! skippable "$p"; then
    echo "heavy=true"
    exit 0
  fi
done
if [ "$seen" -eq 1 ]; then echo "heavy=false"; else echo "heavy=true"; fi
