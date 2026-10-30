# Install

You can run restactd by building it from source or by building a Docker image from a checkout. There are no prebuilt restactd binaries or published images yet; both routes start from a clone of the repository.

> [!NOTE]
> restactd has no tagged release yet. The container image is built for version tags only, so no image or server binary is published yet.

## Build from source

restactd is built and tested on x86-64 Linux. Each release builds the `restact` client (with `restact mcp`) for x86-64 and arm64 Linux and for Apple-silicon macOS. Other platforms, Intel Macs included, build from source untested. Windows is not supported.

You need `rustup` 1.28 or later, `git`, `make`, `curl`, a C toolchain and network access. The first build compiles Wasmtime and takes several minutes.

```sh
git clone https://github.com/stackumi/restactd
cd restactd
rustup toolchain install                 # the pinned toolchain from rust-toolchain.toml
cargo install cargo-component --locked   # builds the JavaScript runner; compiles from source
make build-js-runner                     # the JavaScript verb tier
cargo run -p restactd                    # serves http://127.0.0.1:8080
```

The checkout pins Rust 1.99.1 and the `wasm32-wasip2` target in `rust-toolchain.toml`, so `rustup toolchain install` fetches exactly that.

The server prints its build as the first line on stdout. A build from source reports `dev` as its version, and the commit it was built from, read from git in every profile; `commit=unknown` appears only when there is no git checkout and `RESTACT_BUILD_COMMIT` is unset. A published release build reports its version number instead of `dev`. Without starting it, `cargo run -p restactd -- --version` (or `restactd --version` for an installed binary) prints the same line.

In a second terminal, check that the server is up:

```sh
curl localhost:8080/healthz
```

```text
ok
```

The `restact` command line is a separate binary from the same checkout: `cargo build -p restact` writes `target/debug/restact`. The [quickstart](quickstart.md) uses it, and the [reference](../cli.md) lists its commands.

Run `cargo run -p restactd` from the repository root. The host looks for the runners and example verbs at paths relative to the working directory.

### Optional pieces

Without them the server still starts. It omits a language tier whose runner is missing: discovery does not list the language, and an upload in it returns `415`. With `RESTACT_EXAMPLES=1` it also prints a `warning:` line for each example verb it cannot find.

| You want | Run | Notes |
|---|---|---|
| Python verbs | `make build-py-runner` | Pure Rust; fetches `monty` from crates.io, pinned to an exact version. |
| The Rust example verbs | `make build-examples` | Needs `cargo-component`. Builds the demo verb behind `demo:run`, which the host seeds only with `RESTACT_EXAMPLES=1`. |
| Everything | `make build-all` | Host, example verbs and both runners. |
| The browser playground | `make run` | Sets `RESTACT_EXAMPLES=1` and serves the built-in site at `http://127.0.0.1:8080/playground.html`. |

`./scripts/bootstrap.sh` installs the whole toolchain in one step: the pinned Rust, the `wasm32-wasip2` target, `wasm-tools`, `cargo-component`, `wac` and `wkg`, and the repository's git hooks. It is idempotent. You need it only if you will write Rust verbs or work on the repository; the JavaScript path above needs `cargo-component` alone.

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

## Run with Docker

The `Dockerfile` is a multi-stage build. The builder stage compiles the host, the example verbs and both runners. The runtime stage is the distroless `cc-debian13` base, with no shell and no package manager, running as the non-root uid 65532. It contains the binary, the built verbs and the runners. You need Docker, `git` and `make`.

```sh
git clone https://github.com/stackumi/restactd
cd restactd
make docker-build      # builds ghcr.io/stackumi/restactd:dev with both scripting tiers
make docker-run        # serves http://127.0.0.1:8080 until Ctrl-C
```

Things to know about the image:

- It listens on `0.0.0.0:8080` inside the container, and `make docker-run` publishes that port on `127.0.0.1` only. `PORT=0.0.0.0:8080 make docker-run` publishes it on every interface, which serves an unauthenticated server to your network unless you configure authentication.
- It persists to the `/data` volume. `make docker-run` mounts the named volume `restact-data` there, so data survives restarts.
- It answers only to the `Host` names `localhost`, `127.0.0.1` and `[::1]` until you set `RESTACT_ALLOWED_HOSTS` to the names your clients use.
- It has a health check that calls `/healthz` every 30 seconds.
- `make docker-run` also turns on the built-in site and playground (`RESTACT_BUILTIN_SITE=1`) and the example content (`RESTACT_EXAMPLES=1`); the image itself seeds no example content.

For a lighter image with no JavaScript or Python tier, use `make docker-build-core`. It builds faster and serves only compiled verbs.

Pass any configuration variable with `docker run -e`. [Run with Docker](../operate/docker.md) covers volumes, compose and process isolation.

## Check the install

With the server running, discovery lists what this build supports:

```sh
restact discover
```

Look for `text/javascript` in the `languages` line (`service.acceptedSourceLanguages` in the raw document, which `curl localhost:8080/.well-known/restact` also returns). If it is missing, the JavaScript runner was not built or was not found; rerun `make build-js-runner` and restart from the repository root.

> [!WARNING]
> With no authentication configured, every caller is anonymous and may deploy, replace or delete any verb. The default bind address keeps that to your machine. Read [Add authentication](../guides/authentication.md) and the [production checklist](../operate/production.md) before you expose a host.

## Next

Follow the [Quickstart](quickstart.md) to deploy a verb. Every environment variable is listed in [Configuration](../configuration.md).
