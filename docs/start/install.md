# Install

For the [book club quickstart](quickstart.md), you need the **restactd server**
with its JavaScript runner and **curl**. The `restact` command line client is
optional. Install it too for the [two-caller walkthrough](../guides/caller-walkthrough.md)
or the [MCP bridge](../guides/ai-agents.md#2-use-the-restact-mcp-bridge).

| If you want to… | Start here |
|---|---|
| Try the code in this checkout | [Build from source](#build-from-source) |
| Run a packaged binary | [Download an archive](#download-a-release) if [GitHub Releases](https://github.com/restact/restactd/releases) lists one for your platform |
| Use Docker | [Run a published image](#run-a-container-image) if available, or [build an image](#build-a-docker-image) from the checkout |

If there’s no published release yet, use the source instructions. Once your
server starts, [check the install](#check-the-install) in a second terminal.

## Download a release

On [GitHub Releases](https://github.com/restact/restactd/releases), look for the archive named for your platform.

| Platform | Target |
|---|---|
| Linux, x86-64 | `x86_64-unknown-linux-gnu` |
| Linux, arm64 | `aarch64-unknown-linux-gnu` |
| macOS, Apple silicon | `aarch64-apple-darwin` |

Source builds on other platforms, including Intel Macs, are untested. Windows is unsupported.

Set `VERSION` to the release tag without its leading `v`, including any `-rc` suffix. The commands use `0.1.0-rc.3` and x86-64 Linux as examples. Replace both values with the ones you selected.

### Pick an archive

Both server archives include the JavaScript and Python runners. Choose `restactd` for the quickstart. It keeps data in memory unless you set `RESTACT_DATA_DIR` to store it on disk. It refuses to start if you set `RESTACT_DATABASE_URL`.

Choose `restactd-full` if you need PostgreSQL, OpenBao for secrets or OpenTelemetry export. In the `-full` build, setting an OTLP endpoint (`OTEL_EXPORTER_OTLP_ENDPOINT` or a per-signal endpoint) starts the exporter. Setting `OTEL_SDK_DISABLED=true` disables it even with an endpoint configured. See [Observability](../operate/observability.md).

| Archive | Contents |
|---|---|
| `restactd-vVERSION-TARGET.tar.gz` | The host, without PostgreSQL. |
| `restactd-full-vVERSION-TARGET.tar.gz` | The host with PostgreSQL, OpenBao and OpenTelemetry. |
| `restact-vVERSION-TARGET.tar.gz` | The `restact` client and its MCP bridge. |
| `restact-conformance-vVERSION-TARGET.tar.gz` | The conformance runner, for testing another server. |
| `restactd-runners-vVERSION.tar.gz` | The JavaScript and Python runner components, which the host archives also contain, and the wasm-runner pair, which they do not. |
| `restactd-docs-vVERSION.tar.gz` | These docs as static files, built for restact.org/docs. A `.sha256` file sits beside it. |
| `PRODUCT-vVERSION.cdx.json` | The CycloneDX SBOM of one archive product (all its targets) or of one runner component. v0.1.0-rc.1 has none. |
| `checksums.txt` | SHA-256 of every file above. |

### Verify

Download the archives and `checksums.txt` into a fresh directory, then check them. The commands include the optional client. For a server-only install, skip the `restact-v` download and extraction. For the full server, substitute `restactd-full-v` for `restactd-v` in the filenames and paths.

```sh
VERSION=0.1.0-rc.3
TARGET=x86_64-unknown-linux-gnu
base=https://github.com/restact/restactd/releases/download/v$VERSION
curl -fLO $base/restactd-v$VERSION-$TARGET.tar.gz
curl -fLO $base/restact-v$VERSION-$TARGET.tar.gz    # optional client
curl -fLO $base/checksums.txt
sha256sum -c checksums.txt --ignore-missing
```

On macOS, use `shasum -a 256 -c checksums.txt --ignore-missing`. The release workflow also records a build provenance attestation for each archive, which the GitHub CLI checks:

```sh
gh attestation verify restactd-v$VERSION-$TARGET.tar.gz --repo restact/restactd --deny-self-hosted-runners
```

When a release lists `restactd-v$VERSION.cdx.json`, that file is the SBOM of the `restactd` archives and is attested to them. Add `--predicate-type https://cyclonedx.org/bom` to the command above to check it.

### Unpack and run

```sh
tar -xzf restactd-v$VERSION-$TARGET.tar.gz
tar -xzf restact-v$VERSION-$TARGET.tar.gz          # optional client
export PATH="$PWD/restactd-v$VERSION-$TARGET/bin:$PWD/restact-v$VERSION-$TARGET/bin:$PATH"
restactd --version
restactd                                 # serves http://127.0.0.1:8080
```

Leave `restactd` in the foreground and [check the install](#check-the-install)
in a second terminal with curl. To use the optional client there, change to the
directory where you unpacked both archives, set `VERSION` and `TARGET` and run
the `export PATH=` line again.

Data stays in memory until you set `RESTACT_DATA_DIR`, for example `RESTACT_DATA_DIR=$PWD/data restactd`.

Each per-target archive unpacks to one directory named like the archive, holding `bin/`, `share/` where it has one, `README.md`, `CHANGELOG.md`, `LICENSE` and `THIRD-PARTY-LICENSES.txt`. The last lists the third-party crates that archive contains with their licences and licence texts. The host archives hold:

```text
restactd-v0.1.0-rc.3-x86_64-unknown-linux-gnu/
  bin/restactd
  share/restactd/runners/js_runner.wasm
  share/restactd/runners/py_runner.wasm
  share/restactd/runners/SHA256SUMS
  share/restactd/types/js/restact.d.ts
  share/restactd/types/js/restact-web.d.ts
  share/restactd/types/python/restact.pyi
  share/restactd/types/python/__builtins__.pyi
```

Use the [editor type declarations](../../sdk/README.md#editor-types-for-javascript-and-python-verbs)
in `share/restactd/types/` for JavaScript and Python completions. The `restact`
client archive includes the same four files under `share/restact/types/`.

The runners tarball unpacks to the same `share/restactd/runners/` layout, beside `LICENSE` and its own `THIRD-PARTY-LICENSES.txt`, with one more directory for hosts that embed the wasm-runner (restactd itself does not load it):

```text
share/restactd/runners/js_runner.wasm
share/restactd/runners/py_runner.wasm
share/restactd/runners/SHA256SUMS
share/restactd/runners/wasm-runner/wasm_compiler.wasm
share/restactd/runners/wasm-runner/wasm_runner.wasm
share/restactd/runners/wasm-runner/wasm-runner.json
share/restactd/runners/wasm-runner/SHA256SUMS
```

The wasm-runner's files, their checksums and how a host pins them are in [The wasm-runner](../reference/wasm-runner.md).

The host finds the runners by their place next to the binary: a `restactd` in `bin/` looks in the sibling `share/restactd/runners/`, so the JavaScript and Python tiers work from the unpacked directory without any setting. If you copy the binary somewhere else, copy `share/` with it and keep the two side by side, for example `/usr/local/bin/restactd` and `/usr/local/share/restactd/`. The runner variables are in [Configuration](../configuration.md).

`restactd --version` prints the same build information as the first line at
startup. A release archive reports its release version and the hashes of
its bundled runners.

### Installing with Cargo

If the version you want is published on crates.io, set `VERSION` to the
crate version without the leading `v`. Include the full `-rc.N` suffix for
a release candidate. Cargo skips prereleases unless you name one explicitly.

```sh
VERSION=0.1.0-rc.3
cargo install --locked --version "$VERSION" restactd
```

Cargo installs the binary alone. For the JavaScript quickstart, use a host
archive, [build the runner](#build-from-source) or unpack the matching
`restactd-runners` archive. Set `RESTACT_JS_RUNNER_WASM` to the full path
of `js_runner.wasm` and, for Python, `RESTACT_PY_RUNNER_WASM` to the full
path of `py_runner.wasm`. [Configuration](../configuration.md#seeding-and-runners)
also covers pinning the runner hashes.

A packaged crate with `.cargo_vcs_info.json` reports the crate version
and reads the commit from that file. A regular Git checkout reports
`dev` by default, even with `cargo build --release`.

### Linux requirements

The Linux binaries need glibc 2.28 or later. That covers Debian 10, Ubuntu 20.04, RHEL 8 and anything newer; Ubuntu 18.04 and Amazon Linux 2 are too old. On an older system the loader stops with `version 'GLIBC_2.xx' not found`; see [Troubleshooting](../operate/troubleshooting.md#the-system-glibc-is-too-old).

### macOS

The macOS binaries are unsigned and not notarized. If you downloaded the archives with a browser, clear the quarantine flag on the unpacked directories, or Gatekeeper refuses to open the binaries:

```sh
xattr -dr com.apple.quarantine restactd-v$VERSION-$TARGET restact-v$VERSION-$TARGET
```

## Run a container image

Releases publish two images to `ghcr.io/restact/restactd`:

| Image | Tags | Contents |
|---|---|---|
| slim | `VERSION`, `X.Y`, `latest` | Filesystem store only. |
| full | `VERSION-full`, `X.Y-full`, `full` | Adds PostgreSQL, OpenBao and OpenTelemetry. |

Set `VERSION` in your shell to the image tag from
[GitHub Releases](https://github.com/restact/restactd/releases), for example
`VERSION=0.1.0-rc.3` for the slim image of release `v0.1.0-rc.3`. Omit the leading `v`.
Release candidates have only the exact `VERSION` and `VERSION-full` tags.

```sh
docker run --rm -p 127.0.0.1:8080:8080 -v restact-data:/data \
  -e RESTACT_ALLOW_UNAUTHENTICATED_BIND=1 \
  "ghcr.io/restact/restactd:${VERSION:?Set VERSION to a published image tag}"
```

The container listens on `0.0.0.0` internally. This local example publishes
only on loopback and sets `RESTACT_ALLOW_UNAUTHENTICATED_BIND=1` so it can
start without credentials. Before giving anyone else access, configure
[authentication](../guides/authentication.md) and
[allowed host names](../operate/docker.md#allowed-host-names).

The image contains the server. Use curl on your machine to
[check the install](#check-the-install). The named volume keeps your work
across restarts. Use a fresh volume for the [quickstart](quickstart.md).
To use the optional client, [unpack the `restact` archive](#unpack-and-run)
on your machine and put its `bin/` on your `PATH`.

To pin an exact image, stop the local container with Ctrl-C and inspect
the tag you chose.

```sh
docker buildx imagetools inspect "ghcr.io/restact/restactd:${VERSION:?Set VERSION to a published image tag}"
```

Set `DIGEST` to the full top-level digest from the output or the release
notes, including the `sha256:` prefix. Set `SECRET` to your HS256 signing
secret. For a local test, generate one with `SECRET=$(openssl rand -base64 48)`.
This authenticated example uses a separate data volume.

```sh
docker run --rm -p 127.0.0.1:8080:8080 -v restact-auth-data:/data \
  -e RESTACT_JWT_SECRET="${SECRET:?Set SECRET to your signing secret}" \
  "ghcr.io/restact/restactd@${DIGEST:?Set DIGEST including the sha256 prefix}"
```

Each image carries its third-party notices at `/usr/local/share/doc/restactd/THIRD-PARTY-LICENSES.txt`.

The attestation check also works on an image: `gh attestation verify oci://ghcr.io/restact/restactd:$VERSION --repo restact/restactd --deny-self-hosted-runners`. [Run with Docker](../operate/docker.md) covers volumes, host names, compose and process isolation.

## Build from source

If you already have a checkout, start at `rustup toolchain install` in the repository root. The project builds and tests restactd on x86-64 Linux.

You need `rustup` 1.28 or later, `git`, `make`, `curl`, a C toolchain and network access. The first build compiles Wasmtime and takes several minutes.

```sh
git clone https://github.com/restact/restactd
cd restactd
rustup toolchain install                 # the pinned toolchain from rust-toolchain.toml
# cargo-component builds the JavaScript runner from source
cargo install cargo-component --locked --version 0.21.1
make build-js-runner                     # the JavaScript verb tier
cargo run -p restactd                    # serves http://127.0.0.1:8080
```

The checkout pins Rust 1.100.1 and the `wasm32-wasip2` target in `rust-toolchain.toml`, so `rustup toolchain install` fetches exactly that.

Use `cargo run -p restactd -- --version` to check the build without starting it.
A checkout normally reports `dev` and the Git commit. If the build has no
commit information, it reports `commit=unknown`. See
[build-time variables](../configuration.md#build-time-variables) for
`RESTACT_BUILD_COMMIT` and `RESTACT_RELEASE_VERSION`.

Run the server from the repository root so it finds the runner. Leave it
running and [check the install](#check-the-install) with curl in a second terminal.

### Build the optional client

In the second terminal, from the same checkout, build the [`restact` client](../cli.md)
and put the local binaries on your path for this shell.

```sh
cargo build -p restact
export PATH="$PWD/target/debug:$PATH"
restact --url http://127.0.0.1:8080 discover
```

### Optional pieces

The server starts even if a runner is missing, unless [`RESTACT_REQUIRE_SCRIPT_TIERS`](../configuration.md#seeding-and-runners) names its language. It leaves that language out of discovery and returns `415` for uploads in that language. When loading a seed bundle, the server skips `optional` entries whose modules are missing. See [Seed content at startup](../seeding.md).

| You want | Run | Notes |
|---|---|---|
| Python verbs | `make build-py-runner` | Pure Rust; fetches `monty` from crates.io, pinned to an exact version. |
| The Rust example verbs | `make build-examples` | Needs `cargo-component`. Builds the demo verb behind `demo:run`, which the host seeds only when `RESTACT_SEED_DIRS` names `examples/`. |
| Everything | `make build-all` | Host, example verbs and both runners. |
| The browser playground | `make run`, then `make playground` | `make run` seeds the two bundles through `RESTACT_SEED_DIRS` and admits the playground's origin; `make playground` serves the static page at `http://127.0.0.1:9160`, which calls the host on `:8080`. |

`./scripts/bootstrap.sh` installs the whole toolchain in one step: the pinned Rust, the `wasm32-wasip2` target, `wasm-tools` and `cargo-component` at their pinned versions, the repository's git hooks, and the gate tools through mise (gitleaks, cargo-deny, cargo-nextest, shellcheck, node, actionlint and zizmor). It also checks that PyYAML and jsonschema are importable. It is idempotent. You need it only if you will write Rust verbs or work on the repository; the JavaScript path above needs `cargo-component` alone.

If you use [mise](https://mise.jdx.dev), `mise.toml` in the repository pins the same toolchain.

`make help` lists every target.

### Change the port

If another program is using `127.0.0.1:8080`, pick a free port for your
server. For example, to use port 9180 from a checkout, run this in the
server terminal.

```sh
RESTACT_BIND=127.0.0.1:9180 cargo run -p restactd
```

For an installed binary, use `RESTACT_BIND=127.0.0.1:9180 restactd`.
Use the same port in the checks and client commands below. Stop your
own foreground server with Ctrl-C when you’re done.

## Build a Docker image

The `Dockerfile` is a multi-stage build. The builder stage compiles the host, the example verbs and both runners. The runtime stage is the distroless `cc-debian13` base, with no shell and no package manager, running as the non-root uid 65532. It contains the binary, the built verbs and the runners. You need Docker, `git` and `make`.

```sh
git clone https://github.com/restact/restactd
cd restactd
make docker-build      # builds ghcr.io/restact/restactd:dev with both scripting tiers
make docker-run        # serves http://127.0.0.1:8080 until Ctrl-C
```

For a fresh book club example, use `make docker-run DOCKER_SEED_DIRS= DATA_VOL=restact-books` with a new volume name. Otherwise, the following defaults apply.

- It listens on `0.0.0.0:8080` inside the container, and `make docker-run` publishes that port on `127.0.0.1` only. The image has no authentication, so `make docker-run` passes `RESTACT_ALLOW_UNAUTHENTICATED_BIND=1` only while it publishes on loopback: `PORT=0.0.0.0:8080 make docker-run` is refused at boot rather than serving an unauthenticated host to your network. To expose it, run `docker run` with `RESTACT_JWT_SECRET` (see [Run with Docker](../operate/docker.md)).
- It persists to the `/data` volume. `make docker-run` mounts the named volume `restact-data` there, so data survives restarts.
- It answers only to the `Host` names `localhost`, `127.0.0.1` and `[::1]` until you set `RESTACT_ALLOWED_HOSTS` to the names your clients use.
- It has a health check that calls `/healthz` every 30 seconds.
- `make docker-run` also seeds the example content (`RESTACT_SEED_DIRS`) and admits the playground's origin (`RESTACT_CORS_ALLOW_ORIGIN`); the image carries the bundles under `/app/` and seeds nothing until the variable names them.

For a lighter image with no JavaScript or Python tier, use `make docker-build-core`. It builds faster and serves only compiled verbs.

Pass any configuration variable with `docker run -e`. [Run with Docker](../operate/docker.md) covers volumes, compose and process isolation.

## Check the install

Confirm the server you started is listening at the expected address.
In a second terminal, use that address to check the process, store and
available languages.

```sh
BASE=http://127.0.0.1:8080
curl -fsS -w '\n' "$BASE/healthz"
curl -fsS -w '\n' "$BASE/readyz"
curl -fsS "$BASE/.well-known/restact"
```

Expect `ok`, then `ready`, then a JSON [discovery document](../concepts/discovery.md).
Look for `text/javascript` in `service.acceptedSourceLanguages`. If it’s missing,
check that the archive’s `share/restactd/runners/` directory sits alongside
`bin/`. For a source build, rerun `make build-js-runner` and restart the server
from the repository root.

> [!WARNING]
> With no authentication configured, every caller shares the same anonymous identity. Anyone who can reach a fresh local server can change its code and data. Keep it on loopback. Read [Add authentication](../guides/authentication.md) and the [production checklist](../operate/production.md) before you expose a host.

## Next

With a fresh server running, [create the club’s library](quickstart.md#create-the-library)
using the `BASE` you set above. See [Configuration](../configuration.md) for all
server settings. Before hosting other people’s code, review the
[security model](../architecture/security-model.md) and work through the
[production checklist](../operate/production.md).
