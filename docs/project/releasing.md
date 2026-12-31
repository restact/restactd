# Releasing

Merge the version bump to `main` so the binaries, images and crates report the right version. Rehearse the release on that merge commit, then tag the same commit to start the release workflow.

## Where the version lives

The lockstep crates (`restactd`, `restact-cwasm`, `restact-conformance` and `restact`) share one number: `[workspace.package] version` in the root `Cargo.toml`. Each says `version.workspace = true`. The same file carries the exact `=` requirements in `[workspace.dependencies]`, and `Cargo.lock` carries the members' `version` lines. `CHANGELOG.md` has an `## [Unreleased]` heading that becomes the release heading.

`restact-sdk` has its own version in `sdk/rust/Cargo.toml`, with its own changelog at `sdk/rust/CHANGELOG.md`. Its entry in `sdk/rust/Cargo.lock` and in the lockfiles of the seven SDK examples (`word-count-sdk`, `summarize-sdk`, `clock-probe-sdk`, `obj-probe-wscope-sdk`, `obj-probe-sdk`, `bytes-sdk`, `http-sdk`) must match it.

Three files ship inside a crate and tell the reader which version to install: `cli/README.md` (the workspace version), `sdk/rust/README.md` and `sdk/rust/src/lib.rs` (the SDK version). A published crate can't be corrected, so the bump script updates them.

A tag `vX.Y.Z` must equal the workspace version. A binary built with `RESTACT_RELEASE_VERSION=X.Y.Z` fails to build if the crate version differs, and a build without the variable prints `dev` as its version, unless the crate came from `cargo package` (a crates.io install), which prints the crate version.

## Bump

Write the release notes under `## [Unreleased]` in `CHANGELOG.md` first. Then, from the root of a clean branch:

```sh
scripts/release/bump-version.sh 0.1.0                  # a final release, dated today
scripts/release/bump-version.sh 0.1.0 --date 2026-11-01
scripts/release/bump-version.sh 0.1.0-rc.1             # a release candidate
scripts/release/bump-version.sh 0.2.0 --sdk 0.2.0      # also bump the SDK
```

Pass `--sdk` whenever `sdk/rust` changed since the last release tag, its `wit/` copy included (`git diff --stat <last-tag> -- sdk/rust`), for a candidate too: `scripts/release/bump-version.sh 0.1.0-rc.2 --sdk 0.1.0-rc.2`. Without it the changed SDK carries a version that is already released, and neither the script nor `--check` reports that.

A version is `MAJOR.MINOR.PATCH` with an optional `-prerelease`, no leading `v` and no build metadata, and it must be greater than the current one in semver order (`rc.2` is below `rc.10`, and `rc.1` is below the final). `--sdk` follows the same rule against the SDK's current version.

The script checks everything before it edits anything, so a refused bump leaves the tree as it was. It edits text only: no cargo, no network. It refuses a bump that would leave an older version anywhere in the three crate docs. A final version renames `## [Unreleased]` to `## [X.Y.Z] - DATE` and puts a fresh empty `## [Unreleased]` above it, and it refuses an empty Unreleased section. A release candidate leaves the changelog alone. It never commits, tags or pushes.

## Check

```sh
scripts/release/bump-version.sh --check
make check-version          # the same --check, as the CI gate
scripts/release/preflight.sh --tag vX.Y.Z   # what the release workflow runs first
make check-notices          # the notices files agree with the scripts and pins; `make notices-verify` also regenerates them
```

`--check` edits nothing. The bump script's own tests run in `make release-static`. It fails when a member has its own version, an `=` requirement or a lock entry differs from the workspace version, an SDK lock differs from `sdk/rust/Cargo.toml`, one of the three crate docs names another version or none, or a changelog has no `## [Unreleased]` heading. CI runs `make check-version` in the `static` job on every pull request.

## Third-party notices

Every archive, the runners tarball and each image ships `LICENSE` and a `THIRD-PARTY-LICENSES.txt` listing the third-party crates in that artifact with their licence texts. There are thirteen generated files under `release/notices/`: `restactd`, `restactd-full`, `restact` and `restact-conformance` for each of the three targets, and `restactd-runners.txt`. They carry no crate versions, so a version-only dependency bump regenerates them byte-identical. `fingerprint.txt` records, per dependency graph and crate name, the declared licence expression and the hashes of the crate's licence files, and `notices.lock` records the hashes of the generator's own inputs and of every output. Never edit these files by hand.

Run `make notices` and commit the result when a gate below names it. That happens after a change to `Cargo.lock`, `deny.toml`, the release feature lists, the Rust toolchain pin or the WASI SDK version that adds or drops a crate, changes a licence expression, or changes a licence text. The weekly Dependabot cargo group usually passes untouched, but a bump of a crate that carries its licence text inside its source files (`ring` in particular) can change a fingerprint and needs the regeneration. The command needs cargo-about 0.9.3 (pinned in `mise.toml`, installed by `scripts/bootstrap.sh`) and a registry, and takes several minutes.

| Gate | Checks | Runs in |
|---|---|---|
| `make check-notices` | Offline, no cargo. The expected files exist and no others, the generator's own inputs match `notices.lock`, the product table agrees with the release scripts, and the pinned-text ties below hold. | The `static` job, `preflight.sh` and `release-local.sh` |
| `make notices-fingerprint-check` | Runs `cargo fetch` and `cargo metadata` per graph and compares each crate's licence expression and licence-file hashes with `fingerprint.txt`. It fails when a crate is added or removed, an expression changes, or a licence text changes. A version bump that changes none of these passes. It also fails when the installed Rust toolchain's standard library contains a crate the notices do not name. | The `supply-chain` job on every pull request |
| `make notices-graph-check` | Every crate `cargo tree` shows for a target is in the committed index. It takes seconds. | Each release build leg after the build, the hosted macOS leg included |
| `make notices-verify` | Regenerates everything into a temporary directory and compares it byte for byte with `release/notices/`. | The release `runners` job, and `release-local` on Linux |

A failure message names the crate or file and ends in the fix. "run make notices" means regenerate and commit. A message about a crate with no licence file cargo-about could match, or about an unreviewed `NOTICE` file, means the crate needs an entry in `release/notices/about.base.toml` or `texts.toml` after someone has read its licence. `texts.toml` also says to renew an entry when the crate it covers moved to another version. `make notices` itself refuses to write anything while one of these is open, and a graph-check failure means a crate is built that the committed files do not list, so regenerate on Linux and commit.

Some texts are tied to a version rather than to a fingerprint. `texts.toml` holds an upstream licence file for `monty`, `ruff` and `rquickjs-core` at the version it was fetched for, and `check-notices` fails when `Cargo.lock` moves off that version. Fetch the new upstream file at the published commit, record its repository, commit, path and sha256, and run `make notices`. The same applies to the Rust toolchain and the WASI SDK: the toolchain section carries the standard library text for the version in `rust-toolchain.toml` and the `wasi-libc` and `compiler-rt` texts for `WASI_SDK_VERSION` in `release/versions.env`, so changing either version fails the check until that section is renewed. For a new Rust version, compare the crates listed under the standard library with `library/Cargo.lock` at that Rust tag and their licences with each crate's `Cargo.toml`, and renew `texts/rust-std.txt`: it holds the texts of the crates that are not used under Apache-2.0.

The fingerprint cannot see a bump that adds or changes a licence-bearing file the fingerprint does not already list. `make notices-verify` finds that at tag time, before anything is published, so a release that would ship a stale notices file fails closed. If it fails there, run `make notices` on a branch, merge it and tag again.

## The length of the notes

GitHub refuses a release page over 125,000 characters. When the changelog section is too long, `scripts/release/notes.sh` replaces its longest part (a `###` heading's text) with a link to `CHANGELOG.md` at the tag, and it fails when the rest is still too long.

## The compatibility baseline

Every release names what it implements, in a `## Compatibility baseline` section of its release notes, between the downloads and the verification lines:

```
## Compatibility baseline

- Protocol revision: restact/restact@<40-hex commit>
- WIT package: rest-act:plugin@0.1.0
- WIT digest: sha256:<64-hex>
- Conformance: restact-conformance X.Y.Z
- WIT status: <see below>
```

- The protocol revision is the commit of the [specification repository](https://github.com/restact/restact) whose drafts and registries the release was built and checked against. It is the single line in `release/protocol-revision`, which the bump pull request sets. Set it to the specification's current `main` commit, after checking that restactd implements the drafts at that commit. Before merging the bump pull request, compare the file with `git -C ../restact fetch -q origin && git -C ../restact rev-parse origin/main`, where `../restact` is the specification checkout beside this one. If they differ, update the file in the bump pull request or say in it why not.
- The WIT package is the `package` line of `wit/world.wit`.
- The WIT digest is the SHA-256 of this listing: one line `<sha256 of the file>  <file name>` for each `wit/*.wit` file, sorted by file name in the C locale, exactly as `sha256sum` prints it. It covers the files byte for byte, comments included, so two releases with the same digest ship the same package. Compute it by hand with `(cd wit && export LC_ALL=C && sha256sum *.wit) | sha256sum`.
- The conformance version is the workspace version, the same as the tag. The runner is the `restact-conformance-vX.Y.Z-<target>.tar.gz` archive in the release, and its fixtures travel with it under `share/restact-conformance/fixtures/`. What the suite covers, and what it does not, is on the [Conformance suite](../reference/conformance.md#what-the-suite-covers) page.
- The status line is `- WIT status: frozen.` for a final tag, and `- WIT status: not frozen; it may still change before the final release.` for a prerelease tag, until the freeze steps below change it.

## Release candidates and the freeze

A public release candidate does not freeze the WIT package. The package `rest-act:plugin@0.1.0` freezes at the first tag that has no `-rc` suffix, or earlier if a maintainer declares it. Until then a change to anything under `wit/` still needs a maintainer's approval, and a candidate's release notes say the package may still change. A verb compiled against a candidate has no promise of linking on the final release unless the two notes carry the same WIT digest.

At that first final tag, and not at a candidate, do the freeze steps. The same steps run when a maintainer declares an earlier freeze.

1. Fill in the adoption date and add the byte gate on `world.wit` and its `sdk/rust/wit/` copy, as the freeze list in the Consequences of the WIT freeze decision (`spec/decisions/0116-wit-freeze-scope.md`) describes.
2. Switch the docs to the post-adoption wording.
3. Change the prerelease `WIT_STATUS` in `scripts/release/notes.sh` to `frozen.`, and update its test in `scripts/release/notes-test.sh` in the same change. After the freeze, a later release candidate such as `v0.1.1-rc.1` would otherwise say the package is not frozen.
4. Record the WIT digest from the freezing tag's notes next to the adoption date. For an earlier declared freeze, record the digest the recipe above gives at the declared commit.
5. Record the package text in the spec's registry. At the freezing tag, compute the SHA-256 of each `wit/*.wit` file over its bytes with `(cd wit && export LC_ALL=C && sha256sum *.wit)`. These are not the comment-stripped digests in `wit/.contract-baseline`, and piping this listing to `sha256sum` must give the WIT digest in the tag's notes. Open a pull request on `restact/restact` that adds a row with the tag and digest for each of those files to the table in `registries/capability-interfaces.md` §The text of the package, and rewrites that section's paragraph that says the package is not frozen. For an earlier declared freeze, first cut a release tag that carries the frozen files; if the repository is republished as a fresh snapshot ([#628](https://github.com/restact/restactd/issues/628)), cut it after that, so the tag survives.

## Local dry runs

```sh
make release-local VERSION=0.1.0-dev    # build the tarballs into dist/, smoke them and run the verify checks
make release-images VERSION=0.1.0-dev   # build the slim and -full images from those tarballs; nothing is pushed
```

`release-local` builds the Linux tarballs for the machine's own architecture (x86_64 or aarch64) in a manylinux_2_28 Docker container (macOS builds natively) with the same scripts the workflow calls. `release-images` needs Docker and the tarballs `release-local` left in `dist/`, and builds `linux/amd64` only.

The smoke test also unpacks the `restact` archive alongside `restactd` and puts both on the same `PATH`. Against a fresh host, it checks `restact --version`, `restact deploy` and `restact call` for the hello function, the `pages/{id}:visit` action called twice and `restact get`, the `greeter:spin` refusal (`cpu-budget`), `restact ls objects` and `restact discover` (also `--raw`); and the agent walkthrough's `restact mcp` bridge over stdio: `tools/list`, the bound verb's tool called twice, `get_object`, `call_action`, `deploy_verb` of a second verb with its `list_changed` notification, and `call_action` on it. It then boots a second host with `RESTACT_JWT_SECRET` set and runs the caller walkthrough (`docs/guides/caller-walkthrough.md`): two tokens from `restactd token mint`, the library seed, `library:summary` called as each user and anonymously, the `404` and `403` refusals, the policy change, and the grant in discovery and `/meta`. The `checksums.txt` check on the downloaded archives belongs to the `verify` job.

The image boot smoke also runs the published `docker run` line, with no JWT secret and only `RESTACT_ALLOW_UNAUTHENTICATED_BIND=1`, deploys a JavaScript function and calls it with curl.

The smoke boots one host under process isolation, which refuses to start without Landlock. On a Linux kernel or container that lacks it, run `release-local` with `RESTACT_WORKER_CONFINEMENT=best-effort` set; macOS needs nothing, since the smoke passes `off` there.

## The release workflow

Pushing a `v*` tag runs `.github/workflows/release.yml`; a manual run with a `version` input (the workspace version or an `X.Y.Z-dev` label) is a dry run that stops before `publish`. A manual run also takes a `channel` input, `dry-run` by default or `nightly`. The weekly schedule and a run on the `nightly` channel build a nightly prerelease while the repository is private or the repository variable `NIGHTLY_PRERELEASE` is `true` (any letter case); in a public repository without it, the schedule does nothing and a `nightly` run fails in `preflight`. A nightly of a workspace at `X.Y.Z` is versioned `X.Y.Z-nightly.YYYYMMDD[.N]` (`0.1.0-nightly.20261112`), and one of a workspace at `X.Y.Z-rc.N` is `X.Y.Z-rc.N.nightly.YYYYMMDD[.N]` (`0.1.0-rc.1.nightly.20261112`); its binaries print the workspace version, the `rc` label included. See [Nightly prereleases](../../plugins/README.md#nightly-prereleases). The jobs:

1. `preflight` checks that the tag equals the workspace version, that the changelog section is not empty, that the commit is on `main` and, once another `v*` tag exists, that the bridge pins in `plugins/restact-client/mcp/restact-pins.env` are filled and consistent (the first `v*` tag must carry empty pins).
2. The runner components and the binaries are built (each build leg runs `make notices-graph-check`, and the `runners` job runs `make notices-verify`): Linux x86_64 and aarch64, macOS, and a tarball of the runners. In parallel the `docs` job builds this documentation with the full `make docs-site-check` gate, under `DOCS_SITE=https://restact.org`, `DOCS_BASE=/docs` and `DOCS_REF=v<version>` (the tag that the pages' source-file links point at; empty means `main`), and packs it with `scripts/release/docs-tarball.sh`. The `sbom` job writes one CycloneDX SBOM per archive product and one per runner component with `scripts/release/sbom.sh`; it reads the locked dependency graphs with a pinned `cargo-cyclonedx`, cuts them to the crates the build compiles, and compiles nothing. A run in a private repository, and a nightly, skips the `docs` and `sbom` jobs and the aarch64 and macOS legs.
3. The slim and `-full` images are built from the tarball binaries, each twice with a pinned BuildKit. The two builds must produce the same digests. The image is smoked, then kept for `publish`. BuildKit's own SBOM stays off: a scan of the image would list no crate, because the binaries do not embed their dependency list, and it would add to the bytes the two builds are compared on. Each image's SBOM is written from the built archive instead: the crate SBOM of its flavour, plus the Debian packages of the base image.
4. `verify` checks the asset set, writes `checksums.txt` and renders the release notes as a check; `publish` writes them.
5. `publish` runs only for a `v*` tag pushed to restact/restactd, a public repository, and waits for approval of the `release` environment. It creates the GitHub release, attests the assets and image digests, attests each SBOM to the files or the image digest it describes, and pushes the images (`skopeo copy --all --preserve-digests`) to `ghcr.io/restact/restactd`. It pushes images only while the repository variable `PUBLISH_APPROVED` is `true`.

The docs job's output is two release assets, `restactd-docs-vVERSION.tar.gz` and `restactd-docs-vVERSION.tar.gz.sha256`. The tarball unpacks to one directory, `restactd-docs-vVERSION/`, holding the built site. The restact.org site repository vendors it: `pnpm sync:docs vVERSION` downloads both files from the release, checks the hash and unpacks the site under `/docs`.

Verify a downloaded asset with `gh attestation verify <file> -R restact/restactd --deny-self-hosted-runners`. Add `--predicate-type https://cyclonedx.org/bom` to check its SBOM attestation, which exists for the four products' archives, for each runner component's `.wasm` file and for the images, not for the runners and docs tarballs. The SBOMs list Rust crates and the images' Debian packages. They do not list the Rust standard library, or the C code in the runners: wasi-libc, compiler-rt and, in the JavaScript runner, QuickJS. Image tags are listed in [Run with Docker](../operate/docker.md#released-images). `.github/workflows/docker.yml` is a manual build check and publishes nothing.

## Published releases are immutable

The repository has GitHub's immutable releases turned on. Until a release is published it is a draft, and everything about it can change. Once it is published, its assets and its tag are locked: nothing can add, replace or delete an asset, and the tag cannot be moved or deleted while the release exists. The title, the notes and the pre-release and latest flags stay editable. If a published release is deleted, its tag name can never be used again; a deleted draft's tag name can.

The `publish` job is built around this. It creates the release as a draft, uploads and attests the assets, pushes the images, and publishes with `gh release edit --draft=false --prerelease=…` as its last write. A re-run after a partial failure finds the draft and refreshes it; a re-run after publishing stops before writing anything. Never publish the draft by hand, even one that a failed run left behind; re-run `publish` instead. A hand publish locks whatever assets the draft holds at that moment, and the image push refuses a release that is no longer a draft, so the notes would list image digests that were never pushed. The last step, which sets the pre-release flag, never runs either, so a release candidate would go out as a full release.

A mistake in the notes or the title is fixed by editing them. A wrong asset, or a release cut from the wrong commit, stays as it is: fix it with a new version, the next patch version (or the next `-rc.N` for a candidate), and say in the new release's notes what it replaces. Don't delete the bad release to reuse its tag, because the name cannot come back.

Two tag rulesets cover `refs/tags/v*`: only the maintainers can create a `v*` tag, and no one but an organization admin can move or delete one.

## Publishing the crates

A maintainer publishes the crates to crates.io by hand; the release workflow does not. Do it after `publish` has created the GitHub release, from a clean checkout of the tag, logged in with `cargo login`. Use a short-lived crates.io token scoped to `publish-new`, `publish-update` and `change-owners` for the five crate names. After the last publish, add the other maintainer to each crate with `cargo owner --add <login> <crate>`, then revoke the token. The other maintainer must accept each invitation; revoking the token does not cancel them.

```sh
cargo fetch --locked                                   # package-check runs --offline, so fill the cache first
make package-check sdk-package-check                  # sdk-package-check only when the SDK's version changed
for c in restact-cwasm restactd restact restact-conformance; do cargo package -p "$c" --list --locked | grep -qFx .cargo_vcs_info.json || echo "no vcs file in $c"; done   # each line is a failure
cargo package --manifest-path sdk/rust/Cargo.toml --list --locked --target wasm32-wasip2 | grep -qFx .cargo_vcs_info.json || echo "no vcs file in restact-sdk"   # only when the SDK is published
cargo publish --workspace --dry-run --locked           # packages and builds each crate; uploads nothing
cargo publish -p restact-cwasm --locked
cargo publish -p restactd --locked
cargo publish -p restact --locked
cargo publish -p restact-conformance --locked
cargo publish --manifest-path sdk/rust/Cargo.toml --locked --target wasm32-wasip2   # only when the SDK's version changed; the target is the one sdk-package-check rehearses
cargo owner --add <login> restact-cwasm                # then the same for restactd, restact, restact-conformance and, if published, restact-sdk
```

`restactd` depends on `restact-cwasm` at the exact lockstep version, so `restact-cwasm` goes first: crates.io refuses `restactd` until that version is on the index. The other three depend on none of the five and can go in any order. The dry run resolves `restact-cwasm` from its own overlay, so it passes before that crate is on the index. A published version cannot be replaced, only yanked.

The vcs check matters because `cargo package` writes `.cargo_vcs_info.json` only from a git checkout. Never publish from a source tarball: without the file, `cargo install` prints `dev`, and a published version cannot be replaced. Never publish with `--allow-dirty` either, since the release would then report a `-dirty` commit. A crate unpacked from `cargo package` output carries `.cargo_vcs_info.json`, so `cargo install restactd` and `cargo install restact` report the crate version in `--version`, not `dev`, even though no `RESTACT_RELEASE_VERSION` is set. The commit in that line comes from the same file.

A prerelease (`X.Y.Z-rc.N`) is published the same way. Cargo selects a prerelease only when the requirement names it: `restactd = "0.1.0-rc.1"` or `cargo install restact --locked --version 0.1.0-rc.1`. A requirement such as `"0.1"`, or a bare `cargo install restact`, skips it.

## Release steps

1. Run the bump script on a branch and review `git diff`.
2. Set `release/protocol-revision` to the specification commit the release ships against (see [the compatibility baseline](#the-compatibility-baseline)), run `scripts/release/bump-version.sh --check`, commit, and open the pull request.
3. Merge it when CI is green.
4. Rehearse on the merge commit before anything else lands: `gh workflow run release.yml -R restact/restactd -f channel=dry-run -f version=X.Y.Z[-rc.N]`. A [dry run](#the-release-workflow) stops before `publish`. Go on when it is green, and tag the commit it ran on, even if `main` has moved since.
5. Tag that commit and push the tag: `git tag vX.Y.Z <merge-commit> && git push origin vX.Y.Z`.
6. Approve the `release` environment when `publish` reaches it.
7. Publish the crates (see [Publishing the crates](#publishing-the-crates)).
8. Once the release exists, refresh the bridge pins: `plugins/tools/update-restact-pins.sh vX.Y.Z`, raise the plugin versions, and commit both (see the [release ritual](../../plugins/README.md#release-ritual-restact-binaries)). Do it before the next `v*` tag, whose preflight refuses empty or inconsistent pins. A `v*` tag whose release never published still counts as an earlier tag: delete that dead tag, or re-tag the same name, before cutting the next one. Either needs an organization admin, since the tag ruleset blocks moving and deleting `v*` tags. Only a tag whose release was never published can be handled this way, since a published release's tag name cannot be reused; see [Published releases are immutable](#published-releases-are-immutable).

## The wasm-runner calibration

The calibration tables in [The wasm-runner](../reference/wasm-runner.md#calibration) come from the pair's sha256s. Whenever either wasm file changes, which a Wasmtime bump or an engine-config change does, re-run the calibration in `examples/wasm-runner/calibration/` and update the reference tables in the same pull request. A change that leaves both sha256s as they were does not need a re-run. `results.json` records a fingerprint of the committed files that build the pair (`pair_inputs`), and `make check-calibration-inputs` fails in the static CI job when a change to one of them has not been followed by a re-run or the anchors fold below, which record the new fingerprint. A Dependabot bump to `examples/wasm-runner`'s lock trips it too: it needs the release build plus the anchors fold, or a full re-run if the sha256s change. Any change to either sha256 needs the full re-run (below). The calibrated pair is the Docker release build's (`make release-runners`, which the release workflow's `runners` job also runs). Its `verify` job checks the built `runners/wasm-runner/SHA256SUMS` against `pair_sha256` with `scripts/release/check-calibrated-pair.sh`: a difference fails a release or a dry run and only warns on a nightly. The anchor set is the check only for a release build whose sha256s equal `pair_sha256` in `results.json`: the measured pair is then the published pair, and the check confirms the release build reproduces it. It is seven points (six VALIDATE points and the D13 RUN, about two and a half minutes; the `nested_br_table_one` depth 15,000 point is expected to trap at the compiler's declared 1024 MiB maximum, with a peak of at most 16,384 pages, not to complete), and it does not time the hash cost or inner fuel per second, and it does not cover the shapes, Node or workerd. Three steps, from the repository root:

1. Build the pair: `make release-runners`, which writes `dist/runners/wasm-runner/`.
2. Run the anchors on it, on a quiet machine, reading the load at its start and end:

```sh
WASM_RUNNER_PAIR_DIR=dist/runners/wasm-runner CALIBRATION_ANCHOR_LABEL=release \
  cargo test --release --manifest-path examples/wasm-runner/harness/Cargo.toml --test calibrate -- --ignored --exact calibrate_anchors --nocapture
```

3. Fold the result into the tracked file, which needs no raw runs:

```sh
node examples/wasm-runner/calibration/assemble.mjs --fold-anchors examples/wasm-runner/calibration/runs/anchors-release.json
```

The fold refuses a release pair whose sha256s differ from `pair_sha256`, and a result with a peak or time that disagrees with the full run's needs the full re-run. A full re-run produces the raw runs in `examples/wasm-runner/calibration/runs/`, which git ignores; `assemble.mjs` regenerates `results.json` from them, and only from them. Take the sha256s from the release build (`make release-runners`, `dist/runners/wasm-runner/SHA256SUMS`): a local `make build-wasm-runner` embeds the checkout path, so its bytes differ. A Wasmtime bump from Dependabot never passes on its own: it may arrive split, and it never edits `examples/wasm-runner/wasm-runner.json`. Consolidate it by hand: the Wasmtime pins (`wasmtime`, plus `wasmtime-environ` and `wasmtime-wasi` where a manifest has them) in `host/Cargo.toml`, `examples/wasm-runner/Cargo.toml` and `examples/wasm-runner/harness/Cargo.toml`, the three `Cargo.lock` files and `wasm-runner.json`, which `scripts/release/wasm-runner-test.sh` checks agree. Our own `wasmparser` pins in the same three manifests move with wasmtime's copy, to the version the new Wasmtime uses, and are not bumped on their own.

Each release candidate has its own bump and tag (`v0.1.0-rc.1`), so a candidate binary never reports the final version. A candidate does not freeze the WIT package; see [Release candidates and the freeze](#release-candidates-and-the-freeze).

## If `Cargo.lock` moved too far

The bump edits `Cargo.lock` as text and edits only the members' `version` lines; it runs no cargo. If `git diff Cargo.lock` shows anything else, a cargo command run after the bump (a build, `cargo update`) moved a dependency. Revert that part and send it as a separate pull request, and run `make notices` there if the [notices gates](#third-party-notices) ask for it.
