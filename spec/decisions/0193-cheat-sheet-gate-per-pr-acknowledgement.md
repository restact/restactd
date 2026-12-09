---
status: accepted
summary: >-
  The plugin cheat-sheet review gate no longer commits a sha256 of each canonical doc (sources.lock). A pull
  request that changes a doc listed in plugins/tools/distilled-sources.map must edit one of its cheat-sheets or
  carry a Plugins-Reviewed commit trailer; check-sources-reviewed.sh checks the PR's own commits and fails
  closed for every author.
---
# ADR-0193 — The cheat-sheet review gate is a per-PR acknowledgement, not a committed hash (restactd#2047)

**Status.** Accepted 2026-12-08, approved by Christopher Byrd (maintainer). **Date:** 2026-12-08 · **Amends:** none
(no earlier ADR introduced `sources.lock`; the review rule lives in `CLAUDE.md` and `plugins/README.md`) ·
**Feature token:** none; no host, wire, `wit/`, x-restact schema or registry change · **Driven by:** restactd#2047.

## Context

The plugin skills carry cheat-sheets that people distilled by hand from canonical docs such as
`docs/http-api.md` and `docs/configuration.md`. `plugins/tools/sources.lock` held a sha256 of each of those docs.
`make plugins-check` failed when a hash was stale, and `sync-vendored.sh --update-lock` wrote the new one after the
author had looked at the sheets.

Almost every feature pull request edits `docs/http-api.md` or `docs/configuration.md`. Each such PR rewrote the
same hash line, so any two of them conflicted on it even when their edits to the doc merged cleanly. A hash of
the whole file is a fingerprint of that PR's version of the doc, so no layout of committed hashes can avoid
this. Re-blessing was also often run only to turn the check green, with no record of what was read.

## Decisions

**D1. The acknowledgement is per PR and nothing about it is committed as a hash.** A new file,
`plugins/tools/distilled-sources.map`, lists each canonical doc and the cheat-sheets distilled from it, one
`source -> sheet [sheet...]` line each. `plugins/tools/check-sources-reviewed.sh RANGE` finds the mapped docs
that RANGE changes (a rename or deletion counts). Each passes when RANGE also changes at least one of its sheets,
or when any commit in RANGE has a non-empty `Plugins-Reviewed:` trailer saying what was checked. Otherwise the
script exits 1 and names each doc, its sheets and the two ways out. `sources.lock`, `--update-lock`,
`--check-lock` and the `DISTILLED_SOURCES` array in `sync-vendored.sh` are gone; the map is the only copy of the
list. The verbatim-copy sync (`vendored.manifest`) is unchanged.

**D2. It fails closed, for every author.** A missing map, a malformed map line, a mapped path that does not exist,
an empty or unresolvable range, a git too old to expand the trailer format, or any git error exits 2, which is
red. There is no exemption by author, so an outside contributor's PR is held to the same rule as a maintainer's.

**D3. The map is a reviewed file.** Adding a canonical doc is an edit to the map, and an edit to the map passes
only on the trailer, since a sheet edit cannot vouch for a change to the list the check reads. A PR cannot narrow
what it is checked against without a reviewer seeing a trailer that says so.

**D4. The range is the PR's own commits.** `plugins/tools/ci-sources-range.sh` picks it from the event. For a
pull request it uses the parents of the checked-out merge commit (`HEAD^1...HEAD^2`) after confirming that
`HEAD^2` is the PR head sha. The event's base sha goes stale once the PR merges main in, and would let main's
trailers vouch for the PR. A push to main checks the first-parent step; `workflow_dispatch` and a local
`make plugins-check` check everything since the merge base with `origin/main`, and locally a missing
`origin/main` is exit 2. The `plugins-static` job fetches full history and passes the shas through the
environment, never inline in a `run` line.

## Alternatives considered

- **Keep the lock and re-merge on conflict.** About six conflicts a day on current traffic, each costing a
  re-merge and a full CI run.
- **A hash per distilled section.** Fewer conflicts, not none: the sections the sheets distil are the busiest
  ones, and the heading map rots when a heading is renamed.
- **A merge driver or `merge=union`.** GitHub's mergeability check ignores custom drivers, and union keeps both
  hashes, which fails the check.
- **A file per source, or a bot that re-blesses on main.** The same doc still collides; the bot needs a write
  token.

## Consequences

- No committed file is rewritten by two PRs for one doc, so the conflict class is gone.
- The review is recorded in the commit message, and a trailer has to say something.
- The check reads the PR's commits, so it needs full history in CI and `origin/main` locally.
- Fixture tests (`test-check-sources-reviewed.sh`, `test-ci-sources-range.sh`) run in `make plugins-check` and
  as `make plugins-sources-check-test`.

## Channel reach

None for the HTTP API, `restact mcp`, the executor backends and the stores. The change is to the repository's
CI and to contributor workflow, and it is documented in `CLAUDE.md`, `plugins/README.md` and
`docs/project/contributing.md`.

## Residual risk

- **The acknowledgement is per PR, not per content.** A later push that changes the doc again is covered by an
  earlier trailer. The review is of the PR's final diff, so this is accepted.
- **A trailer is a statement, not proof.** Any non-empty value passes. The gate makes the skipped review
  visible and attributable; it cannot show that the sheets were read.
- **Edits that bypass the PR path** (a direct push to main) are checked only against their parent.

## References

- restactd#2047; `plugins/README.md` (`make plugins-check`); `docs/project/contributing.md`.
- Code: `plugins/tools/check-sources-reviewed.sh`, `plugins/tools/ci-sources-range.sh`,
  `plugins/tools/distilled-sources.map`, the `plugins-static` job in `.github/workflows/ci.yml`.
