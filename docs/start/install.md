# Install

The quickest route is to download a release archive, check it against its checksum and unpack it. You can also run a published container image, or build restactd from a clone of the repository.

## Download a release

Releases are on [GitHub](https://github.com/restact/restactd/releases). Each one carries archives for three platforms, named by Rust target triple:

| Platform | Target |
|---|---|
| Linux, x86-64 | `x86_64-unknown-linux-gnu` |
| Linux, arm64 | `aarch64-unknown-linux-gnu` |
| macOS, Apple silicon | `aarch64-apple-darwin` |

Other platforms, Intel Macs included, build from source untested. Windows is not supported.

The examples below use `VERSION` for the release you want, such as `0.1.0`. Substitute your own, and the target for your machine.

### Pick an archive

The host comes in two flavours. `restactd` is the default: it keeps data in memory, or on the filesystem when `RESTACT_DATA_DIR` is set, and refuses to start if `RESTACT_DATABASE_URL` is set. `restactd-full` adds the PostgreSQL backend, the OpenBao secrets backend and OpenTelemetry export, so pick it for a PostgreSQL cluster or for traces and metrics. The OpenTelemetry exporter in the `-full` build starts when an OTLP endpoint is set (`OTEL_EXPORTER_OTLP_ENDPOINT` or a per-signal one); setting `OTEL_SDK_DISABLED=true` turns it off whatever else is set. See [Observability](../operate/observability.md).

| Archive | Contents |
|---|---|
| `restactd-vVERSION-TARGET.tar.gz` | The host, without PostgreSQL. |
| `restactd-full-vVERSION-TARGET.tar.gz` | The host with PostgreSQL, OpenBao and OpenTelemetry. |
| `restact-vVERSION-TARGET.tar.gz` | The `restact` client and its MCP bridge. |
| `restact-conformance-vVERSION-TARGET.tar.gz` | The conformance runner, for testing another server. |
| `restactd-runners-vVERSION.tar.gz` | The JavaScript and Python runner components, which the host archives also contain, and the wasm-runner pair, which they do not. |
| `restactd-docs-vVERSION.tar.gz` | These docs as static files, built for restact.org/docs. A `.sha256` file sits beside it. |
| `checksums.txt` | SHA-256 of every file above. |

### Verify

Download the archives you want and `checksums.txt` into one directory, then check them:

```sh
VERSION=0.1.0-rc.1
TARGET=x86_64-unknown-linux-gnu
base=https://github.com/restact/restactd/releases/download/v$VERSION
curl -fLO $base/restactd-v$VERSION-$TARGET.tar.gz
curl -fLO $base/restact-v$VERSION-$TARGET.tar.gz
curl -fLO $base/checksums.txt
sha256sum -c checksums.txt --ignore-missing
```

On macOS, use `shasum -a 256 -c checksums.txt --ignore-missing`. The release workflow also records a build provenance attestation for each archive, which the GitHub CLI checks:

```sh
gh attestation verify restactd-v$VERSION-$TARGET.tar.gz --repo restact/restactd --deny-self-hosted-runners
```

### Unpack and run

```sh
tar -xzf restactd-v$VERSION-$TARGET.tar.gz
tar -xzf restact-v$VERSION-$TARGET.tar.gz
export PATH="$PWD/restactd-v$VERSION-$TARGET/bin:$PWD/restact-v$VERSION-$TARGET/bin:$PATH"
restactd --version
restactd                                 # serves http://127.0.0.1:8080
```

`restactd` stays in the foreground. In a second terminal, set `VERSION` and `TARGET` and run the `export PATH=` line again before you use `restact`.

Data stays in memory until you set `RESTACT_DATA_DIR`, for example `RESTACT_DATA_DIR=$PWD/data restactd`.

Each per-target archive unpacks to one directory named like the archive, holding `bin/`, `share/` where it has one, `README.md`, `CHANGELOG.md`, `LICENSE` and `THIRD-PARTY-LICENSES.txt`. The last lists the third-party crates that archive contains with their licences and licence texts. The host archives hold:

```text
restactd-v0.1.0-x86_64-unknown-linux-gnu/
  bin/restactd
  share/restactd/runners/js_runner.wasm
  share/restactd/runners/py_runner.wasm
  share/restactd/runners/SHA256SUMS
  share/restactd/types/js/restact.d.ts
  share/restactd/types/js/restact-web.d.ts
  share/restactd/types/python/restact.pyi
  share/restactd/types/python/__builtins__.pyi
```

The `types/` files are the editor type declarations for JavaScript and Python verbs (see [Editor types](../../sdk/README.md#editor-types-for-javascript-and-python-verbs) in the SDK readme). The `restact` client archive carries the same four under `share/restact/types/`.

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

A release build reports its version number as the first line on stdout, in place of the `dev` a source build prints. `restactd --version` prints that line without starting the server.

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

A release candidate gets only the exact `VERSION` and `VERSION-full` tags. Run one:

```sh
docker run --rm -p 127.0.0.1:8080:8080 -v restact-data:/data -e RESTACT_ALLOW_UNAUTHENTICATED_BIND=1 ghcr.io/restact/restactd:$VERSION
```

The container listens on `0.0.0.0` inside it, so with no authentication configured it refuses to start unless `RESTACT_ALLOW_UNAUTHENTICATED_BIND=1` is set. That is fine for trying it on your own machine. Anywhere else, set `RESTACT_JWT_SECRET` instead (see [Configuration](../configuration.md)).

The image holds the server only. To deploy and call verbs against it, unpack the `restact` archive as in [Unpack and run](#unpack-and-run) and put its `bin/` on your `PATH`; `restact` talks to `http://127.0.0.1:8080`, which is where the command above publishes the container. The [Quickstart](quickstart.md) is the first call to try.

For production, pin the image by digest rather than by tag. The digests are listed in each release's notes, and you can read one from the registry:

```sh
docker buildx imagetools inspect ghcr.io/restact/restactd:$VERSION
docker run --rm -p 127.0.0.1:8080:8080 -v restact-data:/data -e RESTACT_JWT_SECRET="$SECRET" ghcr.io/restact/restactd@sha256:<digest>
```

Each image carries its third-party notices at `/usr/local/share/doc/restactd/THIRD-PARTY-LICENSES.txt`.

The attestation check also works on an image: `gh attestation verify oci://ghcr.io/restact/restactd:$VERSION --repo restact/restactd --deny-self-hosted-runners`. [Run with Docker](../operate/docker.md) covers volumes, host names, compose and process isolation.

## Build from source

Building from source is for working on restactd itself or for a platform with no archive. restactd is built and tested on x86-64 Linux.

You need `rustup` 1.28 or later, `git`, `make`, `curl`, a C toolchain and network access. The first build compiles Wasmtime and takes several minutes.

```sh
git clone https://github.com/restact/restactd
cd restactd
rustup toolchain install                 # the pinned toolchain from rust-toolchain.toml
# cargo-component builds the JavaScript runner; it compiles from source
cargo install cargo-component --locked --version 0.21.1
make build-js-runner                     # the JavaScript verb tier
cargo run -p restactd                    # serves http://127.0.0.1:8080
```

The checkout pins Rust 1.100.1 and the `wasm32-wasip2` target in `rust-toolchain.toml`, so `rustup toolchain install` fetches exactly that.

The server prints its build as the first line on stdout. A build from source reports `dev` as its version, and the commit it was built from, read from git in every profile; `commit=unknown` appears only when there is no git checkout and `RESTACT_BUILD_COMMIT` is unset. Without starting it, `cargo run -p restactd -- --version` (or `restactd --version` for an installed binary) prints the same line.

In a second terminal, check that the server is up:

```sh
curl localhost:8080/healthz
```

```text
ok
```

The `restact` command line is a separate binary from the same checkout: `cargo build -p restact` writes `target/debug/restact`. The [quickstart](quickstart.md) uses it, and the [reference](../cli.md) lists its commands.

Run `cargo run -p restactd` from the repository root. The host looks for the runners at paths relative to the working directory.

### Optional pieces

Without them the server still starts. It omits a language tier whose runner is missing: discovery does not list the language, and an upload in it returns `415`. A seed bundle's `optional` entries whose module is missing are skipped (see [Seed content at startup](../seeding.md)).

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

The host binds `127.0.0.1:8080`. Set `RESTACT_BIND` to move it:

```sh
RESTACT_BIND=127.0.0.1:9180 cargo run -p restactd
```

Only one instance can hold a port. To stop the one on 8080, kill whatever is listening on it:

```sh
lsof -tiTCP:8080 -sTCP:LISTEN | xargs -r kill
```

`make kill` does the same for the configured bind address. Do not use `pkill` on the binary name: it stops every restactd on the machine.

## Build a Docker image

The `Dockerfile` is a multi-stage build. The builder stage compiles the host, the example verbs and both runners. The runtime stage is the distroless `cc-debian13` base, with no shell and no package manager, running as the non-root uid 65532. It contains the binary, the built verbs and the runners. You need Docker, `git` and `make`.

```sh
git clone https://github.com/restact/restactd
cd restactd
make docker-build      # builds ghcr.io/restact/restactd:dev with both scripting tiers
make docker-run        # serves http://127.0.0.1:8080 until Ctrl-C
```

Things to know about the image:

- It listens on `0.0.0.0:8080` inside the container, and `make docker-run` publishes that port on `127.0.0.1` only. The image has no authentication, so `make docker-run` passes `RESTACT_ALLOW_UNAUTHENTICATED_BIND=1` only while it publishes on loopback: `PORT=0.0.0.0:8080 make docker-run` is refused at boot rather than serving an unauthenticated host to your network. To expose it, run `docker run` with `RESTACT_JWT_SECRET` (see [Run with Docker](../operate/docker.md)).
- It persists to the `/data` volume. `make docker-run` mounts the named volume `restact-data` there, so data survives restarts.
- It answers only to the `Host` names `localhost`, `127.0.0.1` and `[::1]` until you set `RESTACT_ALLOWED_HOSTS` to the names your clients use.
- It has a health check that calls `/healthz` every 30 seconds.
- `make docker-run` also seeds the example content (`RESTACT_SEED_DIRS`) and admits the playground's origin (`RESTACT_CORS_ALLOW_ORIGIN`); the image carries the bundles under `/app/` and seeds nothing until the variable names them.

For a lighter image with no JavaScript or Python tier, use `make docker-build-core`. It builds faster and serves only compiled verbs.

Pass any configuration variable with `docker run -e`. [Run with Docker](../operate/docker.md) covers volumes, compose and process isolation.

## Check the install

With the server running, discovery lists what this build supports:

```sh
restact discover
```

Look for `text/javascript` in the `languages` line (`service.acceptedSourceLanguages` in the raw document, which `curl localhost:8080/.well-known/restact` also returns). If it is missing, the JavaScript runner was not built or was not found; for a release archive, check that `share/restactd/runners/` sits next to `bin/`; for a source build, rerun `make build-js-runner` and restart from the repository root.

> [!WARNING]
> With no authentication configured, every caller is anonymous and may deploy, replace or delete any verb. The default bind address keeps that to your machine. Read [Add authentication](../guides/authentication.md) and the [production checklist](../operate/production.md) before you expose a host.

## Next

Follow the [Quickstart](quickstart.md) to deploy a verb. Every environment variable is listed in [Configuration](../configuration.md). To run a host for other people, follow the [production checklist](../operate/production.md) and read the [security model](../architecture/security-model.md).
