# Development

To run the server from a checkout, start with the toolchain setup and the
build commands below. The test tables help you choose a suite for your change.
For a tour of the code, read [Architecture](architecture.md).

## Toolchain

From the repository root, run the setup script. You can run it again safely
and you don't need sudo.

```sh
./scripts/bootstrap.sh
```

The script installs Rust, the WebAssembly target, the component tools
(`cargo-component` at the version CI uses and `wasm-tools` at the version
`mise.toml` pins) and the Git hooks.

For `make ci` and your first `git commit`, `mise.toml` also pins gitleaks
(the pre-commit secret scan), cargo-deny, cargo-nextest (parallel `host-tests`),
shellcheck, node, actionlint and zizmor. If you have [mise](https://mise.jdx.dev),
the script runs `mise install`. Otherwise, it lists missing tools and where
to get them.

If setup fails after mise has installed a tool, check your `PATH`. The script
exits with an error if your shell can't find a tool that `make` needs.
In Bash, add `eval "$(mise activate bash)"` to your shell startup file, or put
mise's shims directory on `PATH`. Open a new shell and rerun setup.

The Python checks (`openapi-validate`, `plugins-check`, `check-toolchain-pin`,
`check-actions-pinned-test`, `check-image-pins-test`, `check-image-pins-resolve-test`
and `check-image-pins-resolve`) and `make sync-image-pins` need Python 3.11
or newer with PyYAML and jsonschema. If those packages are missing, setup
uses `pip` to install the hashed wheels from `scripts/ci/requirements.txt`.

On a fresh clone or fork, `plugins-check` needs a local copy of `origin/main`
to compare with your commits. Run `git fetch origin main` first or set
`PLUGINS_RANGE=<revision range>`. Without either, the check exits 2.

**Updating Rust.** The project pins Rust 1.100.1 in [`mise.toml`](../mise.toml).
[`rust-toolchain.toml`](../rust-toolchain.toml) mirrors that version and adds the
`wasm32-wasip2` target, `rustfmt` and `clippy` for rustup and CI. The workspace
`rust-version` in `Cargo.toml` uses the same major and minor version. Update
these files together with the `rust:` tags and digests for the builder and
runners in the Dockerfile and in `release/build.Dockerfile`.
`make check-toolchain-pin` fails if the versions disagree. Fix any new Clippy
warnings. CI installs the exact version through `.github/actions/rust-toolchain`,
so it never depends on the "newest stable" release.

### Formatting

Rust is formatted with rustfmt: `rustfmt.toml` sets the width (120 columns) and the heuristics, so run
`make fmt` before you commit, or let your editor format on save. It covers the workspace and the crates
outside it (`sdk/rust` and each `examples/*`).
`make fmt-check` runs the same check on all of them, and CI's `static` job runs it. The generated
`examples/*/src/bindings.rs` files are marked `#[rustfmt::skip]`, because `make check-bindings` compares them
byte for byte with what the generator writes. The format commit is listed in `.git-blame-ignore-revs`; run
`git config blame.ignoreRevsFile .git-blame-ignore-revs` to have `git blame` skip it. `.editorconfig`
records the indentation for the other languages (four spaces for Python and WIT, two for shell, JavaScript,
YAML and JSON, tabs in the Makefile). Clippy with `-D warnings` and `make fmt-check` are the two style gates.

Branches cut before the format commit (its sha is in `.git-blame-ignore-revs`) take it in once:
`git merge <sha>^`, resolve any conflicts and commit, run `make fmt` until `make fmt-check` passes (or `scripts/format-once.sh --fmt-only`), commit, then `git merge -s ours <sha>` and
`git merge origin/main`. The formatted files stay yours and later `main` commits merge cleanly.

### How long `make ci` takes

On a six-CPU machine, allow 9 to 17 minutes for `make ci` with a warm build
directory and an unchanged tree. A change to the host crate rebuilds the
test binaries and brings the total to about 25 minutes. A cold build takes
about 30 minutes. Machines with fewer cores, including a standard GitHub-hosted
runner, take longer. The black-box suites in `make suites` add about 35 minutes.

| Step | Approximate time with a warm build directory |
|---|---|
| Static checks | 1.5 minutes |
| Clippy and unit tests | 1 to 5 minutes |
| `host-tests` | 5 minutes, plus about 3 to build the runners and examples |
| cargo-deny and the secrets scan | 1 minute |
| Plugin lint | Under 1 minute |

`host-tests` runs the integration binaries concurrently with cargo-nextest.

### Gotchas (read these first)

- The server listens on `127.0.0.1:8080` by default. Stop your own foreground
  server with Ctrl-C or choose another port. Before using
  `lsof -tiTCP:8080 -sTCP:LISTEN | xargs -r kill`, confirm the listener is
  yours and safe to stop. Never use `pkill -f target/debug/restactd`. It can
  kill other sessions' servers on unrelated ports. Run the server in the
  background if you need it across steps.
- Give the black-box suites a free port with `RESTACT_TEST_PORT=<free port>`.
  They default to 8080 and clean up only a restactd on the selected port.
  `RESTACT_CONFORMANCE_PORT` is an alias for `conformance-test.sh`.
- The workspace members are `host`, `host/cwasm`, `conformance` and `cli` (the `restact` client and
  its MCP bridge).
  `examples/` and `sdk/` are excluded: they build for `wasm32-wasip2` (with `cargo-component`, or
  plain `cargo build --target wasm32-wasip2` for the SDK), not the host toolchain.
- The JavaScript tier is interpreted, not compiled. Build the trusted QuickJS runner component once with
  `scripts/build-js-runner.sh` (needs `cargo-component` + the `wasm32-wasip2` target; the `rquickjs`
  build fetches a WASI SDK and compiles QuickJS from C). A checkout that skips it just starts without
  the JS tier (discovery omits it, and an upload with `?lang=text/javascript` returns `415`).
- With `curl` and bound-verb routes, pass `{id}` with `-g` (globoff) or URL-encoded as
  `%7Bid%7D`; otherwise curl's glob expansion mangles the path.

## Make targets

The top-level [`Makefile`](../Makefile) has shortcuts for Cargo commands,
the `scripts/` test suites, CI checks and Docker builds. Run `make` or
`make help` to list targets by task. You can also run the commands directly.

| Target | Runs |
|---|---|
| `make build` | `cargo build -p restactd`, then `cargo build -p restact` (the client), debug |
| `make build-release` | `cargo build -p restactd --release` |
| `make build-all` | host + the example verbs + both scripting-tier runners |
| `make run` | `RESTACT_SEED_DIRS=examples:docs cargo run -p restactd` with the playground's origin admitted through `RESTACT_CORS_ALLOW_ORIGIN`: the host with the example content (`make kill` stops a running instance) |
| `make playground` | serves `examples/playground/`, a static page with no build step, on `127.0.0.1:9160` (`PLAYGROUND_PORT` overrides it, and `make run` admits only port 9160, so an override needs `RESTACT_CORS_ALLOW_ORIGIN` set to match); it calls the host `make run` starts |
| `make test` / `make clippy` | workspace unit tests / the clippy lint gate |
| `make ci` | most of the CI gate set locally: the static guards, the unsafe-code guard, clippy (default features plus `openbao`, `otel` and `postgres`, and `make clippy-guests` for the SDK and both runners), unit and host tests, cargo-deny, the secrets scan and the plugin checks. The black-box suites are `make suites` |
| `make check-rust-snippets` | compiles the verb templates and the whole-crate Rust blocks of `docs/guides/rust.md` against the in-tree SDK (needs the `wasm32-wasip2` target). Mark a whole-crate block in that guide with `<!-- verb-crate: FEATURES -->` on the line before its fence |
| `make host-doc` | `cargo doc` for the restactd library with `postgres`, `otel` and `openbao`: a missing doc comment on a public item or a broken doc link fails, as in CI's lint-test job |
| `make smoke` / `make conformance` | the headline black-box suites |
| `make suites` | the CI `suites-host` and `suites-lanes` jobs: builds the runners and the example verbs, then restactd's own tests, the black-box suites (the lane manifest, serial) and the MCP bridge suites; smoke and conformance run with the JS/Python tiers **required** |
| `make docker-build` / `make docker-run` | build and run the container image (see [Docker](#docker)) |

Variables are overridable, e.g. `make docker-run PORT=127.0.0.1:9090`.

## Build / run

Run these commands from the repository root. The server stays in the foreground,
so use a second terminal for requests. By default it starts with an empty
in-memory store and no authentication. Keep it on loopback.

```sh
cargo build -p restactd          # or: make build
cargo run   -p restactd          # serves the API on :8080; `make run` adds the example
                                      # content (RESTACT_SEED_DIRS=examples:docs) and admits the playground's origin
```

Build `restactd` and `restact` with separate commands. A single `cargo build -p restactd -p restact`
merges the two packages' dependency features, so the `cargo run -p restactd` after it recompiles about
twenty shared crates.

Build an example verb (from its own directory, since it's outside the workspace):

```sh
cd examples/word-count && cargo component build --release
```

`make build-all` builds the host, the example verbs, and the JS/Python runners in one step, after
which `make run` has the demo, docs, and both scripting tiers available.

## Test

Most black-box scripts start their own server. Give the suite a free port
or stop your own local server first.

| Command | Covers |
|---|---|
| `./scripts/spike-smoke.sh` | The security spine end-to-end (~290 assertions): invocation, limits, routing/taxonomy, the upload allow-list, composition, auth, idempotency, async ops, discovery/OPTIONS, data properties. Fast, local. |
| `./scripts/conformance-test.sh` | The full [conformance suite](../conformance/), run against **both** the in-process and process-isolation backends. |
| `./scripts/auth-test.sh` | HS256 bearer auth, `public`/`owner` policy matchers, runs-as-caller. |
| `./scripts/checkpoint-test.sh` | The durable store: an uploaded verb + its module survive a host restart, checkpoints and clean-reset, both backends. |
| `./scripts/cas-test.sh` | The object plane, both backends: CAS (`If-Match`, `obj.setAtIf`), `obj.path()`, atomic-invocation, property removal, object-capability parity, policy inheritance, governed creation, the refusal-detail identity scrub. |
| `./scripts/verb-contract-test.sh` | The verb boundary, both backends (needs both runners): attested host codes, invocation write scope, the http switch off after a restart, fenced records, the object path cap, queued JS promise work, the playground CORS preset, the caller's own access to a verb (`GET …/access`). |
| `./scripts/http-verbs-test.sh` | HTTP-shaped verbs, both backends: header ceiling, composition, the SDK world, `Idempotency-Key` claim fate (needs the py runner). |
| `./scripts/quota-test.sh` | Per-tenant invocation/compute quotas, fail-closed. |
| `./scripts/isolation-test.sh` | The per-request process-isolation backend. |
| `./scripts/egress-test.sh` | The mediated outbound call (feature `mediated-egress`): the boot-time configuration checks, a credentialed round trip, and that the secret never reaches the caller, the logs or stored objects. |
| `./scripts/llm-test.sh` | The `llm` capability against a stub provider on loopback, in-process: a JavaScript and a Python verb read `text`, the dropped-content flag and the stop reason of a text-only reply and of one with a tool-use block (needs both runners). |
| `./scripts/transport-test.sh` | The Host allowlist, the cross-origin (CSRF) check and the non-loopback bind interlock. |
| `./scripts/body-budget-test.sh` | The per-node request-body byte budget and the anonymous shares of it and of the request slots: a full budget answers 503 and a full share 429, each with `Retry-After`, and does nothing, bodiless requests are exempt, async inputs stay charged until the operation ends, `off` restores the earlier bound, and a malformed limit variable refuses boot. |
| `./scripts/body-deadline-test.sh` | The total request-body deadline: a trickled body is cut with 408, and a request that outlives the outer deadline answers 504. |
| `./scripts/postgres-test.sh` | The optional PostgreSQL active-active backend: two nodes + a worker over one Postgres prove the cross-node guarantees. Needs the `postgres` feature + docker (or `RESTACT_DATABASE_URL`, whose database the suite empties between phases: point it only at a disposable one). |
| `./scripts/bench-invoke.sh` | Informational micro-benchmark of the hot path: latency, cold start and memory per tier, plus a mixed read, write and listing workload with sign-in, with `oha` (see [Performance](operate/performance.md)). **Not** pass/fail. |
| `./scripts/bench-isolation.sh RESULTS_DIR` | Informational benchmark of isolated invocation against deployed verb, distinct digest and object counts, with per-phase worker timing (see [Performance](operate/performance.md)). **Not** pass/fail, never in CI. |
| `python3 openapi/scripts/validate.py` | The `x-restact` JSON Schema + every example + docs. |

The conformance suite is the executable definition of "compliant"; the others target the reference
host specifically. **Both must stay green on both executor backends.**

### Against an arbitrary server

The `conformance-test.sh` wrapper builds and starts its own host on localhost and pins the runner
to `http://127.0.0.1:$RESTACT_TEST_PORT` (default 8080), so it ignores an externally-set `RESTACT_BASE_URL`. To test an external
server, run the runner binary directly (it honors `RESTACT_BASE_URL`):

```sh
cargo build -p restact-conformance
RESTACT_BASE_URL=https://your-host ./target/debug/restact-conformance
# fixtures: RESTACT_FIX_DEMO/_WC/_NET/_HTTP/_OBJPROBE/_OBJPROBE_EVENT/_BYTES (component paths the
# runner deploys; a check whose fixture is unset or unreadable skips, naming the variable)
# optional: RESTACT_CONFORMANCE_TOKEN=<bearer> (the default client), RESTACT_TOKEN_ALICE/BOB
# (the AUTHZ checks; empty → skipped), RESTACT_CONFORMANCE_NO_SETUP=1 (pre-deployed fixtures),
# RESTACT_FIX_COUNTER (JavaScript fixture; the check is skipped without it).
```

### Coverage

CI reports unit and functional coverage separately. Neither percentage blocks a merge.

| Command | What it measures |
|---|---|
| `make coverage` | Unit line coverage of the host crate with default features, from the in-process `cargo test` suite (`http_tests.rs` and the per-module `#[cfg(test)]` tests). |
| `make coverage-functional` | Functional line coverage: the host binary is instrumented (`cargo llvm-cov show-env`) and driven through `postgres-test.sh` + `spike-smoke.sh`, capturing the running binary and its worker subprocesses. |

The optional PostgreSQL backend (`host/src/pg/*.rs`) and the cross-node
wiring in `boot.rs`, `server/` and `worker.rs` (`open_backends` / `readyz` / the LISTEN-loop spawners / `build_worker_executor`)
are not unit-testable in-process, because they need a real database or a separate worker process. A
real-database "unit" test would exercise Postgres, not the type under test. So the PostgreSQL backend is
excluded from the unit number (`make coverage` builds default features, so `pg/*.rs` isn't compiled)
and earns its confidence as a functional percentage instead.

A module with thin or zero unit coverage must carry a correspondingly higher functional number.
`pg/*.rs` should be near-fully covered by `make coverage-functional` (`postgres-test.sh` exercises it
end to end), while a unit-heavy module like `policy.rs` leans on the unit number. When you add code
that can only be reached cross-node or through a real database, add the assertion to the relevant
black-box suite rather than reaching for a unit test that can't exist.

## Docker

The multi-stage [`Dockerfile`](../Dockerfile) builds the
host plus the example verbs. Both scripting-tier runners come from a stage that runs
[`scripts/release/runners-inner.sh`](../scripts/release/runners-inner.sh), the same script and pins
(`release/versions.env`, with a checksum-verified WASI SDK) as the release, so the image carries the
release's runner bytes. The runtime image is a slim,
non-root Debian that binds `0.0.0.0:8080` and persists to a `/data` volume. The image sets
`RESTACT_ALLOWED_HOSTS=localhost`, so it answers only to `localhost`, `127.0.0.1` and `[::1]` until you
override it with the names clients use.

Choose either the Make targets or the raw Docker commands. Run the health
check in a second terminal while the container is running.

```sh
make docker-build                    # docker build -t ghcr.io/restact/restactd:dev . (IMAGE=restactd for a plain local name)
make docker-run                      # -p 127.0.0.1:8080:8080 (loopback only; with no authentication a wider PORT is refused at boot), persisting to the `restact-data` volume
# raw equivalents:
docker build -t restactd:dev .
docker run --rm -p 127.0.0.1:8080:8080 -v restact-data:/data -e RESTACT_ALLOW_UNAUTHENTICATED_BIND=1 restactd:dev
curl localhost:8080/healthz          # -> ok
```

- The two scripting tiers are on by default. For a faster, lighter build that omits them, use
  `make docker-build-core` (`--build-arg WITH_JS=false --build-arg WITH_PY=false`); the host then
  starts without the JS/Python tiers, and `?lang=text/javascript` or `?lang=text/x-python` uploads return `415`.
- The first (cold) build is slow: the JS runner downloads a WASI SDK and compiles QuickJS from C.
- Configure the container with the same environment variables as a native run; see
  [Configuration](configuration.md#examples) for a Docker example and the full variable reference.
- Release archives are built by the release workflow. `make release-local VERSION=0.1.0-dev` (a `*-dev` label, or exactly the workspace version) builds the same tarballs into `dist/`, smoke-tests them (on a kernel without Landlock, set `RESTACT_WORKER_CONFINEMENT=best-effort` so the process-isolation boot can start) and runs the verify checks, and `make release-images VERSION=0.1.0-dev` builds the two images from them without pushing. The steps a maintainer follows to cut a release are in [Releasing](project/releasing.md).
- The `Dockerfile` build above is for development, and it targets `linux/amd64`. Its runners stage always builds as
  amd64, so on an arm64 Linux host register amd64 emulation (binfmt with QEMU) first.
  [`.github/workflows/docker.yml`](../.github/workflows/docker.yml) runs it on demand as a build and boot check; it publishes nothing.
  Released images are assembled from the release tarballs by [`release/image.Dockerfile`](../release/image.Dockerfile); see [Releasing](project/releasing.md).

## Pull requests

Before you open a pull request, run `make ci` and the suites that cover your change. A draft pull
request runs only the light CI jobs: the static guards, the plugin lint, the supply-chain scans and the
final `suites` check. A draft that changes more than the docs skip-list (below) also runs the compile
gate (`make check-unsafe` and the workspace clippy), and `suites` fails if that gate fails.
The docs-site build ([`docs-site.yml`](../.github/workflows/docs-site.yml)) also runs when the
change touches its inputs. A pull request that is ready for review also runs the heavy jobs. The compile
gate runs first, and `lint-test` (the full clippy and the
unit tests) runs beside it. When the gate passes, restactd's own tests (`suites-host`), the black-box
suites (`suites-lanes`) and the gated otel, PostgreSQL and wasm-runner jobs start together; nothing waits
on `lint-test`. The required check, "spike-smoke + conformance (JS + Python required)", is the final
`suites` job. It passes when the gate and both suites jobs succeeded, or when the classifier skipped them
on purpose (a docs-only change). A part that was skipped behind a red gate or cancelled in a live run fails
it. In a cancelled run the job ends cancelled, which still blocks a merge without showing a red failure.
Each later push runs
the heavy jobs again and cancels the earlier run, so a draft is a cheap place for work in progress. On
`main` a run that has started always finishes: it is the integration check, and only `main` saves the rust
caches that pull requests restore. During a burst of merges one more run waits, and the newest push replaces it.

The scheduled run (the cron in `ci.yml`) is the clean nightly: it runs every job and every gate, restores and saves no
cache, builds cargo non-incrementally like every other hosted run, repeats the conformance suite on the process-isolation
host (`RESTACT_CONFORMANCE_REPEAT_ISO=1`), and has its own concurrency group, so it never
cancels or waits behind a push to `main`. A red nightly is a real break on merged code, because no cache masks it.
Its verdict is reported on its own: the last-green lookup behind the docs-only skip counts push runs only, so a
nightly never becomes the base.

Run `make docs-site-install` to install the site dependencies, including LikeC4 and the Chromium browser that renders diagrams.
Then run `make docs-site-preview` to build the site and serve it on loopback at `DOCS_SITE_PORT` (default 9191).
Use `make c4-local` to explore the architecture model on its own.

Every CI job runs on GitHub-hosted runners: pushes, scheduled and manual runs, and pull requests, forks
included. Each `runs-on` is a pinned image label (`ubuntu-26.04`, or a pinned macOS or Arm label in the release
matrix), never `*-latest`, so an image move arrives as a deliberate pull request. `make check-runner-routing`
refuses `self-hosted`, `arc-*`, `*-latest`, a variable or any other expression in a `runs-on`, and a matrix
whose values are not all on its allowlist; it also refuses a job with no `timeout-minutes`. A hosted VM is
smaller than a workstation, so a timing-sensitive test can fail there where it passes locally. A re-run may
unblock a pull request only alongside a filed issue: a flaky failure is a bug to root-cause, not to retry away.

The restact organization has no self-hosted runner registered, so a pull request
that specifies `runs-on: self-hosted` has nowhere to run. A pull request runs
its own copy of `check-runner-routing`, so the check can catch mistakes but
can't enforce runner isolation on its own.

The DCO check ([`dco.yml`](../.github/workflows/dco.yml)) runs on every pull request, drafts included, and
fails when a non-merge commit lacks a `Signed-off-by:` line matching its author. It is not a required check,
so a failure does not block a merge.

Once a week, [`weekly-package.yml`](../.github/workflows/weekly-package.yml) checks that every crate
we publish would still publish: `make package-check-verify` builds each workspace crate from its own
`.crate` against the live crates.io index, and `make sdk-package-check` dry-runs `restact-sdk`.
Nothing is uploaded. It runs only once the repository is public, on a GitHub-hosted runner, and a red run
is the signal. The heavy CI jobs keep the fast offline form, `make package-check`.

A workflow run from a fork waits for a maintainer to approve it, for every outside collaborator.
Read the diff, including `.github/`, `scripts/` and `Makefile`, before approving: an approved run
executes that code on a GitHub-hosted runner with a read-only token and no secrets.

A ready pull request into `main` skips the heavy jobs when every file it changes is on the skip-list in
[`scripts/ci/classify-changes.sh`](../scripts/ci/classify-changes.sh): files under a `docs/`
subdirectory (except `docs/guides/rust.md`, which `make check-rust-snippets` compiles) or `docs-site/`, top-level `docs/*.md` pages, most design records in `spec/decisions/`, and
top-level Markdown and licence files. Test hosts seed fixture pages rather than the live ones, so prose
changes need no heavy run. Markdown elsewhere in the tree (for example under `cli/`, which the bridge
embeds) and non-Markdown files directly in `docs/` are not on the list. A ready pull request whose base
is any other branch runs every job but `postgres-lib` and `postgres-conformance`, because retargeting it to `main` starts no new run and a skipped job
would carry over.

The otel, PostgreSQL and wasm-runner jobs, the MCP bridge and plugin end-to-end suites inside the `suites-lanes` job, and the
QuickJS memory-limit cells under ASan and UBSan (a step of `lint-test`, `make quickjs-memlimit-asan`)
run only when the change touches what they test.
[`scripts/ci/classify-jobs.sh`](../scripts/ci/classify-jobs.sh) decides this from the changed paths
and, for otel and PostgreSQL, from whether a changed file contains `feature = "otel"`,
`feature = "openbao"` (the otel job runs those tests too) or `feature = "postgres"`. A push to `main` runs every CI job but `postgres-lib` and `postgres-conformance`. The ASan cells run when a changed path is under
`examples/js-runner/quickjs/`, on a push to `main`, on a manual run, and every night (the `nightly` workflow).

The `nightly` workflow also runs the two slow gates of the patched QuickJS, which no pull request runs:
`make quickjs-upstream-test` (quickjs-ng's own tests on the patched engine) and `make quickjs-differential` (the pristine
and the patched JS runner give the same results, and each patched builtin stays within its cost budget).

The `postgres` job runs the PostgreSQL store's own tests, the other library tests its steps name, the `admin_durable` test
target, and the black-box PostgreSQL suites. A
library test that uses a database and lives outside `host/src/pg/` needs its name in one of those steps to run with a database on a pull request. The
`postgres-lib` job runs every library test with a database and both runners required. [`scripts/ci/pg-lib-part.py`](../scripts/ci/pg-lib-part.py)
deals the tests over two jobs, each with a database of its own, and fails a part that did not run exactly its share. A new `#[ignore]` test needs its name in that script's list. The job is slow, so it
runs in the clean nightly and on a manual run only. The `postgres-conformance` job runs the conformance suite against a host on PostgreSQL, in process
and with process isolation, on the same occasions. A failure in either makes the nightly red; neither is part of the required check.

The otel job builds with the `otel` and `openbao` features and runs only what they add, not the whole suite a
second time.
[`scripts/ci/otel-tests.sh`](../scripts/ci/otel-tests.sh) runs:

- the lib tests that exist with `--features otel,openbao` and not without them (the diff of two
  `--lib -- --list` runs, computed each time, so a new feature-only test is picked up by construction and
  an empty diff fails the job), plus the `telemetry::` and `spans_tests::` modules whole;
- each `host/tests` binary (about 69) whose source mentions `otel` in any case, every `adr0100_*`
  binary, and every binary that uses a helper module (a dir with no `main.rs`, such as `support/`)
  that mentions it. A module gated on `feature = "openbao"` must be in the script's table too, or the job fails and
  names it. Binaries in `scripts/ci/thread-pins.sh` keep their thread pin.

Every other test already runs without the features in `host-tests.sh`, and `make clippy-features`
compiles every target with them on. `make ci-otel` runs the same script, and
`make otel-tests-test` (a static gate) self-tests the binary selection.

### Suite lanes

The `suites-lanes` job runs every black-box suite through one script,
[`scripts/ci/lanes.sh`](../scripts/ci/lanes.sh), from one manifest,
[`scripts/ci/lanes.txt`](../scripts/ci/lanes.txt); `make suites` runs the same pair, so local and CI
runs cover the same list. `make check-lanes` (a static gate) fails when a `scripts/*-test.sh` suite is
missing or listed twice, a fixed-port or shared-binary suite (the `restact mcp` suites, `cli-test.sh`,
`plugins-e2e.sh`) is outside lane C, or the lane port blocks overlap. A new suite goes into the manifest
or, with a reason, into the exclusion list in `scripts/ci/test-lanes.sh`, and needs a line in
[`scripts/ci/suite-floors.txt`](../scripts/ci/suite-floors.txt): `make check-lanes` also runs
`scripts/ci/check-suite-floors.sh`, which fails when a suite holds fewer assertion sites (or fewer
`RESTACT_ISOLATION=process` legs) than its floor, has no floor, or a floor names a deleted suite.
`check-suite-floors.sh --update` raises floors and adds the new suite's, `--update --prune` drops a deleted suite's line, and
lowering one is a hand edit that shows in review. The counting lexer is `scripts/ci/suite-sites.py` ([scripts/README.md](../scripts/README.md#assertion-floors)).

| Setting | Meaning |
|---|---|
| `RESTACT_LANES=1` (default) | every entry serially, in manifest order, on port 9171. In CI the `suites-lanes` job and its lanes step get 130 and 120 minutes, against 75 and 65 for three lanes. |
| `RESTACT_LANES=3` | the `warmup` entries first (the cargo builds, spike-smoke, the `restact` build variants; a failure stops the run), then lanes A, B and C concurrently on port blocks 9181, 9191 and 9201, each with its own `TMPDIR` under `<base>/<lane>/tmp`; `<base>` is `$RUNNER_TEMP/lanes` in CI and a fresh `mktemp -d "$TMPDIR/lanes.XXXXXX"` (printed) locally. |
| repository variable `RESTACT_CI_LANES` | CI's value for `RESTACT_LANES` (unset means 1); the workflow's timeouts follow it. |
| `RESTACT_LANES_ONLY=a,b`, `RESTACT_LANES_DRY_RUN=1` | run only those labels; print the plan (lane, port, `TMPDIR`, command) and exit. |
| `RESTACT_GATE_MCP`, `RESTACT_GATE_PLUGINS_E2E` | `false` skips a gated entry; both run unless `false`, so `make suites` runs them, and CI passes the classifier's `mcp` and `plugins_e2e` results. |
| `RESTACT_GUESTS_PREBUILT=1` | exported by `lanes.sh` to every suite: they skip their example (`cargo component build` and SDK) and runner builds and exit 2 if a `.wasm` is missing, so no lane rewrites a file another lane reads. Unset (a standalone run), suites build their own guests. |
| `RESTACT_LANES_TIMEOUT` | per-suite timeout in seconds (default 1200, sized for a cold debug build in warmup). |

No suite stops its lane at the first failure; the step fails if any suite failed or did not run. Each
suite's log is replayed in a collapsible group, cut to its first 200 and last 2,000 lines with a marker naming the
elided count. The whole log stays in the lane directory, and goes in the `suite-lanes` artifact when the step fails.
A failure adds an error annotation with its last `FAIL` lines. In CI, a failed suite's log also has the backtrace of any `bash`
that crashed up to then, in that suite, an earlier one or another lane (`scripts/ci/shell-core-trace.sh`). The step summary lists wall time per suite, with CPU
steal time from `/proc/stat`, the contention figure a hosted VM offers. A `FAIL` line mentioning 408 or 504 adds a warning, a likely sign that the host was starved of CPU. A failed or timed-out suite's line also carries
the runner's memory counters at that moment (the cgroup's `memory.max`, `memory.peak`, `oom` and `oom_kill`, and
the node's pressure when readable), so a host the kernel killed shows as a rise in `oom_kill`; the job's start and
end CPU probes (`scripts/ci/cpu-probe.sh`) print the same counters, and on a VM also the CPU model, `nproc`, load,
steal and iowait since boot and over the bracket, `free -m`, `df -h`, the runner image and the shell and
coreutils versions. The lane logs (`*.log`, `*.rc`, `*.secs`, `*.mem`, and the logs in a
failed suite's kept run directory; no data directories) are uploaded as the `suite-lanes` artifact for 7 days when the step fails, is cancelled or times out. Serial mode streams live. Local runs use ports 9171-9174, 9181-9184, 9191-9194 and 9201-9204, and the cleanup after each suite SIGTERMs a restactd listening on them, so do not hand-run a suite on those ports meanwhile. `RESTACT_LANES_PORTS="warmup=N A=N B=N C=N"` moves the blocks (the runner self-test uses 39171 and up). A suite that turns flaky only
under lanes is moved to another lane or given a looser wall-clock margin, never retried.

`make check-bare-wait` (with `make check-bare-wait-selftest`) refuses a `wait` with no pid and a background job in
`$(...)` that nothing waits on, in the tracked shell scripts: a bare `wait` joins a leaked job too. An empty
`"${pids[@]}"` is a bare wait at run time, so guard an array that can be empty.

To try lanes on CI without changing the variable, run `ci.yml` by hand with its `lanes` input
(`gh workflow run ci.yml -f lanes=3`); the input wins over the variable for that run only.

### Dependabot image bumps

Every container image is pinned by tag and digest, and Dependabot bumps the pins it can read: the
`FROM` lines of the Dockerfiles, the compose files' `image:` lines, and
[`scripts/ci/image-pins/Dockerfile`](../scripts/ci/image-pins/Dockerfile), a never-built list of the images
pinned only in scripts, the Makefile and workflows. The same pins are copied into those places and
into these docs, and `check-image-pins` (in the static job) requires every copy to match a tracked
pin, tag and digest. A Dependabot image PR therefore goes red until you run `make sync-image-pins`
on its branch and push. The target rewrites every stale copy to the tracked pin, then runs the check.
A new image pinned outside a Dockerfile or compose file needs a `FROM` line in the tracker first.

The tracker is not under `.github/`: GitHub refuses a Dependabot `docker` or `docker-compose` pull request
that writes under that directory, and one such entry blocks the whole docker group. `check-image-pins`
fails on a `dependabot.yml` entry for either ecosystem whose directory lies under `/.github`.

A registry that rebuilds its version tags also drops the old digest, which breaks every pull of the pin.
Pin such an image by an immutable tag where the project offers one: the skopeo image is
`quay.io/skopeo/stable:v<version>-immutable`, a tag the skopeo project does not overwrite, and
`scripts/release/image-contract-test.sh` holds the release scripts to that shape. The nightly workflow's
`image pins still resolve` job runs `scripts/ci/check-image-pins-resolve.sh` (also `make check-image-pins-resolve`),
which asks each registry whether every pinned digest is still served. It goes red on a digest the registry
says is gone and on a registry it could not check. `make check-image-pins-resolve-test` is its offline
self-test, and `scripts/ci/check-image-pins.sh --list` prints the pinned refs it checks.

The Playwright image (`PLAYWRIGHT_IMAGE` in the Makefile, tracked by its `FROM` line) and the
`playwright` version in `docs-site/pnpm-lock.yaml` move together, in one PR: after `make sync-image-pins`,
`check-playwright-image-test` stays red until the lockfile locks the same version (and an npm playwright
bump needs the tracker's `FROM` line moved to it first, then the sync).

No workflow step may install packages with apt or `playwright install-deps`; the static job enforces it
(`check-no-apt-test`). The one exception is the clang install of the ASan leg, which the guard allows only as one exact
line directly under its marker comment in `ci.yml` or `nightly.yml`, until the runner image ships clang. The Dockerfile
builds still run `apt-get` inside `docker build`, so an image build can still depend on a Debian mirror.
The hosted image sets apt's own `Acquire::Retries`, so no step overrides it (`check-ci-jobs` refuses one).

CI retries transient network failures: every workflow that runs cargo sets `CARGO_NET_RETRY: 10` at workflow level and no
job, step or script lowers it, and every `curl` download in a workflow or composite action carries `--retry <n>`, `--retry-all-errors`
and `--retry-delay` and writes with `-o`/`-O` (`check-ci-jobs` checks it). The Dockerfile builds do not
inherit the variable.

## Conventions & constraints

- The WIT package `rest-act:plugin@0.1.0` ([`wit/`](../wit/)) is frozen: `wit/world.wit` is not
  edited, and a breaking change needs a new package version. An addition stays in 0.1.0 as a new
  function on an interface outside `world.wit`, a new interface or a new file, behind its own discovery feature token, needs a maintainer's
  approval, and lands as a single change set across every component built against
  the package, including `host/wit/`, the packaged copy the host compiles against; `make
  check-host-wit` fails when it differs from `wit/`, and `make check-wit-contract` fails when a byte of
  `world.wit` changes. See
  [WIT interfaces](reference/wit.md#stability).
- [`openapi/x-restact-extension.schema.json`](../openapi/) is `additionalProperties: false`. Extend
  it through new `$defs`, then run the validator.
- Design decisions are recorded in `spec/decisions/`, indexed in its README. When you make a
  non-obvious design decision, add or extend a record. Deferred work is a
  [GitHub issue](https://github.com/restact/restactd/issues).
- In the `RESTACT_WORKER` subprocess path, only the response goes to stdout. All diagnostics use
  `eprintln!` (stderr); never `println!` on that path.
- Optional features are discovery-gated. Advertise them in `service.features`; a verb may require a
  feature, and the host returns `501` if it is unsupported. Keep new features optional and
  advertised.
- Extend `scripts/spike-smoke.sh` (fast, local) and the conformance suite whenever observable
  behavior changes.

## Extending the host

| You want to… | Start in… |
|---|---|
| Add or change a route | `host/src/server/router.rs` (the axum router) and `host/src/server/dispatch.rs` (`handle_act` dispatch). |
| Change how verbs resolve/bind | `host/src/registry.rs`. |
| Add a capability or execution behavior | `host/src/wasm_exec.rs` (and a new gated WIT world in `wit/`). |
| Add an executor backend | implement the `Executor` trait in `host/src/executors.rs`. |
| Change storage | `host/src/store.rs` (the `Store` trait). |
| Change auth/policy/quota | `host/src/auth.rs` / `policy.rs` / `quota.rs`. |
| Add a conformance check | `conformance/src/` (gate it on the discovery document). |

## Repository layout

| Path | Contents |
|---|---|
| `host/` | the `restactd` server crate |
| `wit/` | the WIT worlds verbs are written against |
| `sdk/` | `restact-sdk`, the Rust SDK for verbs |
| `examples/` | example verbs and the JavaScript and Python runner components |
| `examples/playground/` | the static playground page |
| `conformance/` | the black-box conformance suite |
| `cli/` | the `restact` client, including the `restact mcp` bridge |
| `plugins/` | agent skills for Claude Code, Codex and Cursor |
| `openapi/` | the `x-restact` OpenAPI extension schema and examples |
| `spec/` | maintainer design notes |
| `scripts/` | black-box test suites and build scripts |
| `Makefile`, `Dockerfile` | the build, test and image entry points |

## Where things live

- Concepts and the why: [`concepts.md`](https://github.com/restact/restact/blob/main/concepts.md)
- The [core protocol](https://github.com/restact/restact/blob/main/draft-byrd-restact-protocol-00.md) and the extensions in the [specification index](https://github.com/restact/restact#specification-documents) define the wire format.
- Deferred work: [GitHub issues](https://github.com/restact/restactd/issues)
