---
name: release-version
description: Bump or check the restactd lockstep version (workspace crates, Cargo.lock, CHANGELOG, optionally the SDK) and tag a release. Use before tagging vX.Y.Z, when preparing a release PR, or when make check-version fails.
---

# release-version

The full ritual is `docs/project/releasing.md`. This is the order of operations.

1. Put the release notes under `## [Unreleased]` in `CHANGELOG.md` (a final version refuses an empty section).
   A release candidate leaves that heading in place: the `-rc.N` bump does not rename it, `scripts/release/notes.sh`
   reads it for the candidate's notes, and the final version's bump renames it. Never hand-write an `[X.Y.Z-rc.N]` heading.
2. Bump, on a branch: `scripts/release/bump-version.sh X.Y.Z[-rc.N] [--sdk A.B.C] [--date YYYY-MM-DD]`.
   It edits the root `Cargo.toml` (version and `=` requirements), the members' `Cargo.lock` lines and the
   changelog heading; `--sdk` also edits `sdk/rust` and the `restact-sdk` entries of the SDK locks. A bad or
   non-increasing version fails with the tree untouched. It never commits, tags or pushes.
3. Check: `scripts/release/bump-version.sh --check`, or `make check-version` (also runs the script's tests).
4. Commit, open the release PR, merge on green.
5. Tag the merge commit and push the tag: `git tag vX.Y.Z <merge-commit> && git push origin vX.Y.Z`.
6. Approve the release environments when the run reaches them.
7. Once the release exists, refresh the bridge pins: `plugins/tools/update-restact-pins.sh vX.Y.Z`, then commit the result. Do it before the next tag: that tag's `preflight.sh --tag` refuses empty or inconsistent pins once an earlier `v*` tag exists.

Never edit a member's version by hand: a member says `version.workspace = true`. Never bump with `cargo
update` alone; a dependency must not move in a release PR.
