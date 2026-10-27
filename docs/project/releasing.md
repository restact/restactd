# Releasing

A release is a version bump merged to `main`, then a tag on the merge commit. The tag starts the release workflow; the bump is what makes the binaries, images and crates it builds report the right version.

## Where the version lives

The lockstep crates (`restactd`, `restact-cwasm`, `restact-conformance` and `restact`) share one number: `[workspace.package] version` in the root `Cargo.toml`. Each says `version.workspace = true`. The same file carries the exact `=` requirements in `[workspace.dependencies]`, and `Cargo.lock` carries the members' `version` lines. `CHANGELOG.md` has an `## [Unreleased]` heading that becomes the release heading.

`restact-sdk` has its own version in `sdk/rust/Cargo.toml`, with its own changelog at `sdk/rust/CHANGELOG.md`. Its entry in `sdk/rust/Cargo.lock` and in the lockfiles of the three SDK examples (`word-count-sdk`, `summarize-sdk`, `clock-probe-sdk`) must match it.

A tag `vX.Y.Z` must equal the workspace version. A binary built with `RESTACT_RELEASE_VERSION=X.Y.Z` fails to build if the crate version differs, and a build without the variable prints `dev` as its version.

## Bump

Write the release notes under `## [Unreleased]` in `CHANGELOG.md` first. Then, from the root of a clean branch:

```sh
scripts/release/bump-version.sh 0.1.0                  # a final release, dated today
scripts/release/bump-version.sh 0.1.0 --date 2026-11-01
scripts/release/bump-version.sh 0.1.0-rc.1             # a release candidate
scripts/release/bump-version.sh 0.2.0 --sdk 0.2.0      # also bump the SDK
```

A version is `MAJOR.MINOR.PATCH` with an optional `-prerelease`, no leading `v` and no build metadata, and it must be greater than the current one in semver order (`rc.2` is below `rc.10`, and `rc.1` is below the final). `--sdk` follows the same rule against the SDK's current version.

The script checks everything before it edits anything, so a refused bump leaves the tree as it was. It edits text only: no cargo, no network. A final version renames `## [Unreleased]` to `## [X.Y.Z] - DATE` and puts a fresh empty `## [Unreleased]` above it, and it refuses an empty Unreleased section. A release candidate leaves the changelog alone. It never commits, tags or pushes.

## Check

```sh
scripts/release/bump-version.sh --check
make check-version          # the script's own tests, then --check
```

`--check` edits nothing. It fails when a member has its own version, an `=` requirement or a lock entry differs from the workspace version, an SDK lock differs from `sdk/rust/Cargo.toml`, or a changelog has no `## [Unreleased]` heading. CI runs `make check-version` in the `static` job on every pull request.

## Release steps

1. Run the bump script on a branch and review `git diff`.
2. Run `scripts/release/bump-version.sh --check`, commit, and open the pull request.
3. Merge it when CI is green.
4. Tag the merge commit and push the tag: `git tag vX.Y.Z <merge-commit> && git push origin vX.Y.Z`.
5. Approve the workflow's protected environments when the run reaches them.
6. Once the release exists, refresh the bridge pins: `plugins/tools/update-restact-pins.sh vX.Y.Z`, then commit the result (see `plugins/README.md`).

Each release candidate has its own bump and tag (`v0.1.0-rc.1`), so a candidate binary never reports the final version.

## If `Cargo.lock` moved too far

The bump edits `Cargo.lock` as text and edits only the members' `version` lines; it runs no cargo. If `git diff Cargo.lock` shows anything else, a cargo command run after the bump (a build, `cargo update`) moved a dependency. Revert that part and send it as a separate pull request.
