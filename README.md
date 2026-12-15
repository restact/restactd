<img src="docs/images/restact-wordmark.png" width="320" height="64" alt="REST:ACT">

[![CI](https://github.com/restact/restactd/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/restact/restactd/actions/workflows/ci.yml)
[![Docs](https://github.com/restact/restactd/actions/workflows/docs-site.yml/badge.svg?branch=main)](https://restact.github.io/restactd/)

# restactd

restactd is the reference server for [REST:ACT](https://github.com/restact/restact), a
protocol that lets HTTP clients upload small WebAssembly programs, called verbs, and call them at
a URL, so an API's clients can add behavior next to the server's data without a server release. It
is written in Rust and runs each call in Wasmtime under fuel, memory and time limits.

[Quick start](#quick-start) · [Documentation](https://restact.org/docs/) · [Specification](https://github.com/restact/restact) · [Agent plugins](plugins/README.md)

```http
GET  /v1/greeter:hello?input=Ada    # a function: called with GET, cannot change state
POST /v1/pages/home:visit           # an action: called with POST, may write data
GET  /v1/pages/home                 # the data stored on the object pages/home, as JSON
```

restactd is pre-1.0 and the HTTP surface may change. The
`rest-act:plugin@0.1.0` WIT package is not frozen yet; it freezes at the first release that is not a release candidate, or earlier if a maintainer declares it. The motivation
is in [The problem](https://github.com/restact/restact#the-problem) and
[Compared with other approaches](https://github.com/restact/restact#compared-with-other-approaches)
in the specification repository.

## Quick start

### Download a release

Each release on [GitHub](https://github.com/restact/restactd/releases) has `restactd` and `restact`
archives for Linux (x86-64 and arm64) and Apple-silicon macOS, a `checksums.txt`, and two container
images at `ghcr.io/restact/restactd`. `restactd` is the server and carries the JavaScript and Python
runners; `restact` is the command line client the examples below use. Download both:

```sh
VERSION=0.1.0-rc.1                       # the release you want
TARGET=x86_64-unknown-linux-gnu          # or aarch64-unknown-linux-gnu, aarch64-apple-darwin
base=https://github.com/restact/restactd/releases/download/v$VERSION
curl -fLO $base/restactd-v$VERSION-$TARGET.tar.gz
curl -fLO $base/restact-v$VERSION-$TARGET.tar.gz
curl -fLO $base/checksums.txt
sha256sum -c checksums.txt --ignore-missing   # macOS: shasum -a 256 -c checksums.txt --ignore-missing
tar -xzf restactd-v$VERSION-$TARGET.tar.gz
tar -xzf restact-v$VERSION-$TARGET.tar.gz
export PATH="$PWD/restactd-v$VERSION-$TARGET/bin:$PWD/restact-v$VERSION-$TARGET/bin:$PATH"
restactd                                 # serves http://127.0.0.1:8080
```

`restactd` stays in the foreground and the first start takes a few seconds, so open a second terminal in
the same directory. A new terminal has none of those variables, so set them again with the `PATH` line and
check that the server answers:

```sh
VERSION=0.1.0-rc.1                       # the same release
TARGET=x86_64-unknown-linux-gnu          # the same target
export PATH="$PWD/restactd-v$VERSION-$TARGET/bin:$PWD/restact-v$VERSION-$TARGET/bin:$PATH"
curl localhost:8080/healthz              # ok
```

The commands under [Deploy and call a verb](#deploy-and-call-a-verb) run in that second terminal.
[Install](docs/start/install.md) covers the other archives, the `-full` flavour, macOS, the glibc floor
and the images.

### Build from source

The full test suite runs on x86-64 Linux. Each release builds `restactd`, `restact` and the other
archives for x86-64 and arm64 Linux and for Apple-silicon macOS, and smoke-tests the host archives on their
own platform. Other platforms, Intel Macs included, build from source untested. Windows is not supported.

You need `rustup` (1.28 or later), `git`, `make`, `curl`, a C toolchain and network access for the
first build. The checkout pins Rust 1.100.1 and the `wasm32-wasip2` target in `rust-toolchain.toml`,
and `cargo-component` builds the JavaScript runner; installing it compiles it from source and
takes a few minutes.

```sh
git clone https://github.com/restact/restactd
cd restactd
rustup toolchain install                 # the pinned toolchain from rust-toolchain.toml
cargo install cargo-component --locked --version 0.21.1
make build-js-runner                     # the JavaScript verb tier
cargo run -p restactd                    # serves http://127.0.0.1:8080
```

In a second terminal:

```sh
curl localhost:8080/healthz              # ok
cargo build -p restact                   # the command line client, target/debug/restact
```

The examples below call the client as `restact`; put `target/debug` on your `PATH` or run
`cargo run -p restact --`.

The first build compiles Wasmtime and takes a few minutes. A plain start seeds no example
content. `make build-all` adds the Python runner and the example verbs, and `make run` starts the
host with `RESTACT_SEED_DIRS` naming the two seed bundles (the demo and example verbs, and the main docs pages as objects) and the
playground's origin admitted. `make playground` serves the playground, a static page that calls that host, at `http://127.0.0.1:9160`.

### Run with Docker

Releases publish images to `ghcr.io/restact/restactd` ([Install](docs/start/install.md#run-a-container-image)). Run one:

```sh
VERSION=0.1.0-rc.1                       # the release you want
docker run --rm -p 127.0.0.1:8080:8080 -v restact-data:/data -e RESTACT_ALLOW_UNAUTHENTICATED_BIND=1 ghcr.io/restact/restactd:$VERSION
```

The image holds the server only; `restact` is not in it. In a second terminal, get the client from its
release archive and put it on your `PATH`:

```sh
VERSION=0.1.0-rc.1                       # the release you started
TARGET=x86_64-unknown-linux-gnu          # or aarch64-unknown-linux-gnu, aarch64-apple-darwin
base=https://github.com/restact/restactd/releases/download/v$VERSION
curl -fLO $base/restact-v$VERSION-$TARGET.tar.gz
curl -fLO $base/checksums.txt
sha256sum -c checksums.txt --ignore-missing   # macOS: shasum -a 256 -c checksums.txt --ignore-missing
tar -xzf restact-v$VERSION-$TARGET.tar.gz
export PATH="$PWD/restact-v$VERSION-$TARGET/bin:$PATH"
curl localhost:8080/healthz              # ok
```

The commands under [Deploy and call a verb](#deploy-and-call-a-verb) then run against the container. To build
an image from a checkout instead:

```sh
git clone https://github.com/restact/restactd
cd restactd
make docker-build                        # ghcr.io/restact/restactd:dev, with JavaScript and Python
make docker-run                          # data persists in the restact-data volume
```

The image defaults to `RESTACT_ALLOWED_HOSTS=localhost`, so it answers only to loopback names (that is not access control). `make docker-run` publishes the port on 127.0.0.1 only. With no authentication the host refuses
to start on any other `PORT`, such as `0.0.0.0:8080`: set `RESTACT_JWT_SECRET` and run `docker run` yourself to expose it.

With no authentication configured every caller is anonymous and may deploy, replace or delete any
verb. The default bind address keeps that to your machine. Read
[Security](docs/configuration.md#security) before exposing a host.

## Deploy and call a verb

Upload a JavaScript function and call it with the `restact` command line
([reference](docs/cli.md)):

```sh
cat > hello.js <<'EOF'
function invoke(input) {
  return `Hello, ${input || "world"}!`;
}
EOF
restact deploy hello.js --verb greeter:hello --kind function --produces text/plain
restact call greeter:hello --query input=Ada          # Hello, Ada!
```

`--kind function` makes the verb a function: callers use GET (a POST returns `405`) and the host
refuses any write it attempts. The language comes from the file extension. Verb names are camelCase.
A script verb answers `application/json` unless it says otherwise, so a verb that returns text sets
`produces=text/plain`, as this one does; the next verb returns an object and needs nothing.

Underneath, `deploy` is one `POST` of the file to `/v1/modules`, and `call` is a `GET` on the
verb's route. The same two steps with curl show the raw protocol:

```sh
curl -X POST --data-binary @hello.js \
  'localhost:8080/v1/modules?verb=greeter:hello&kind=function&lang=text/javascript&produces=text/plain'
curl 'localhost:8080/v1/greeter:hello?input=Ada'
```

On `POST /v1/modules` the `lang=` parameter selects the language, as the draft's deployment profile says, and the request's `Content-Type` is not read. Replacing a deployed verb's code with `PUT …:verb/code` takes the language from `Content-Type` instead.

An action bound to every object under `pages/` can write that object's data:

```sh
cat > visit.js <<'EOF'
function invoke(input) {
  const n = Number(obj.get("visits") ?? 0) + 1;
  obj.set("visits", n);
  return { visits: n };
}
EOF
restact deploy visit.js --verb 'pages/{id}:visit' --kind action
restact call pages/home:visit                         # {"visits":1}
restact call pages/home:visit                         # {"visits":2}
restact get pages/home                                # {"visits":2}
```

`pages/{id}` binds the verb to every object under `pages/`. Inside the verb, `obj` is the object
the URL names, and its writes are that object's data, readable with a plain GET. (With curl, `{id}`
needs `-g`; `restact` sends it as written.) Object properties are typed, so the verb stores the number `2` and a plain GET returns it as `2`.

A verb that never returns is cut off:

```sh
echo 'function invoke(input) { while (true) {} }' > spin.js
restact deploy spin.js --verb greeter:spin --kind function
restact call greeter:spin                             # restact: cpu-budget (HTTP 429): CPU budget exhausted
```

Three endpoints show what the host serves:

```sh
restact discover --raw                    # features, languages, default limits, verbs
curl localhost:8080/openapi.json          # OpenAPI 3.1 of the live surface
restact ls objects                        # the objects you can read
```

More in the [Quickstart](docs/start/quickstart.md) and the [HTTP API](docs/http-api.md).

To see one verb give two users different answers, follow [Walkthrough: one verb, two callers](docs/guides/caller-walkthrough.md). It turns on authentication, seeds a few library records with different read policies and calls the same URL as each user.

## Verb languages

| Language | Upload with | Needs |
|---|---|---|
| JavaScript | a `.js` file | the JS runner: `make build-js-runner`, or the Docker image |
| Python | a `.py` file | the Python runner: `make build-py-runner`, or the Docker image |
| Rust with `restact-sdk` | a compiled `.wasm` | plain `cargo build --target wasm32-wasip2`, no runner |
| Any toolchain that emits WASI 0.2 components against `wit/` | a compiled `.wasm` | no runner |

A compiled component is uploaded as a `.wasm` file, with no language flag:

```sh
cargo build --release --target wasm32-wasip2 --manifest-path examples/word-count-sdk/Cargo.toml
restact deploy examples/word-count-sdk/target/wasm32-wasip2/release/word_count_sdk.wasm \
  --verb text:wordCount --kind function
restact call text:wordCount --query 'input=one two three'          # 3
```

See [JavaScript](docs/authoring-verbs.md#javascript-server-side-no-toolchain),
[Python](docs/authoring-verbs.md#python-server-side-no-toolchain),
[Rust](docs/authoring-verbs.md#authoring-in-rust-without-the-sdk) and
[other languages](docs/authoring-verbs.md#language-agnostic-uploads) in the authoring guide, plus
[`sdk/README.md`](sdk/README.md) and [`examples/README.md`](examples/README.md).

## How it works

Verbs, objects, capabilities and the shared budget are explained in
[How it works](https://github.com/restact/restact#how-it-works) in the specification README.
Three things are specific to this host:

- Each call gets its own Wasmtime store with a fuel budget, an epoch deadline and a memory cap. The
  defaults are 200,000,000 fuel, 2 s and 32 MiB; exceeding them returns `429`, `504` or `507`
  respectively (`429` because the call spent its compute budget, which HTTP treats like a rate limit).
- A verb that asks for more is clamped to the `RESTACT_MAX_VERB_FUEL`, `RESTACT_MAX_VERB_MEMORY_MB`
  and `RESTACT_MAX_VERB_WALL_MS` ceilings.
- Imports are the capability list. A verb may import the `rest-act:plugin@0.1.0` interfaces plus
  WASI clocks, random, CLI, I/O and an empty filesystem; `wasi:sockets`, `wasi:http` and any other
  import are refused at upload with `403 disallowed-import`. No interface opens a socket. The
  optional `llm` interface (feature `llm-connector`) asks the host for one bounded model completion
  through an owner-governed connector, sent only to a destination on the operator's
  `RESTACT_EGRESS_ALLOW` list.

See [Architecture](docs/architecture.md) for how the host is put together.

## Configuration

The defaults:

| Setting | Default | Change with |
|---|---|---|
| Listen address | `127.0.0.1:8080` | `RESTACT_BIND` |
| Storage | in memory, lost on exit | `RESTACT_DATA_DIR`, or `RESTACT_DATABASE_URL` with `--features postgres` |
| Authentication | none | `RESTACT_JWT_SECRET`, or `RESTACT_OIDC_ISSUER` + `RESTACT_OIDC_JWKS_URL` + `RESTACT_OIDC_AUDIENCE` |
| Process isolation | off | `RESTACT_ISOLATION=process` (needs a data directory or database) |
| MCP endpoint | off | `RESTACT_MCP=1` |
| JavaScript and Python tiers | on when the runner file exists | `RESTACT_JS_RUNNER_WASM`, `RESTACT_PY_RUNNER_WASM` |

Every variable is listed in [Configuration](docs/configuration.md#environment-variables).

## Running in production

The Docker image is built on a distroless base and runs as the non-root uid 65532, binds `0.0.0.0:8080` inside the container,
keeps data in the `/data` volume and has a `HEALTHCHECK` on `/healthz`. The build arguments
`WITH_JS` and `WITH_PY` are on by default and `WITH_PG` is off; `make docker-build-core` omits the
scripting tiers and `make docker-build-pg` adds the PostgreSQL backend. The released images come in a
slim and a `-full` flavour (PostgreSQL included); see [Run with Docker](docs/operate/docker.md#released-images). The image sets
`RESTACT_ALLOWED_HOSTS=localhost`; override it with the host names clients use, or every other `Host` gets `403`
(see [Run with Docker](docs/operate/docker.md)).

`/healthz` is the liveness probe and `/readyz` the readiness probe; it checks the store. Several
nodes can share one PostgreSQL database through `RESTACT_DATABASE_URL`. See the
[production checklist](docs/operate/production.md) and
[Docker](docs/operate/docker.md).

## AI agents and MCP

For Claude Code, install the plugins from the marketplace in this repository.
`restact-client` teaches an agent to use a running server, and `restact-builder` teaches it to
build a REST:ACT system:

```text
/plugin marketplace add restact/restactd
/plugin install restact-client@restact
/plugin install restact-builder@restact
```

For Codex CLI and Cursor:

```sh
./plugins/install-skills.sh --plugin restact-client --project /path/to/project
```

[Walkthrough: an agent calls a verb on an object](docs/guides/agent-walkthrough.md) deploys a verb, shows it to an
MCP client as a tool and calls it against an object, using only the release archives.

[`restact mcp`](cli/docs/mcp/README.md) is an MCP server (stdio, or Streamable HTTP) that exposes any
REST:ACT server's verbs as tools. Setting `RESTACT_MCP=1` mounts a Streamable HTTP MCP endpoint at `/mcp` on restactd itself;
it is described in [Use restactd from AI agents](docs/guides/ai-agents.md) and listed in
[Configuration](docs/configuration.md#environment-variables).

## Demos

- [Walkthrough: one verb, two callers](docs/guides/caller-walkthrough.md) deploys one function and calls it as two
  users who read different records.
- [`DEMO.md`](DEMO.md) walks through an agent writing and deploying a verb over MCP against a book
  library.
- The [playground](examples/playground/README.md) is a static page for trying a host from a browser: `make run` (or `make docker-run`) starts a host with the example content, and `make playground` serves the page.

## Embedding restactd

restactd is also a Rust library. Your own server adds native verbs and routes with
`HostBuilder::register_native_verb` and `register_route`, calls `restactd::run(builder)`, and keeps
the stock host's environment variables except `RESTACT_DEMO_NATIVE`. The crate is not on crates.io (`publish = false`), so depend on it by
git or path. See [Building applications](docs/building-applications.md).

## Conformance

`conformance/` tests any REST:ACT server over HTTP and runs only the checks for the features that
server advertises. `make conformance` runs it against restactd on both executor backends, and
[`conformance/README.md`](conformance/README.md) covers pointing it at another server.

## Documentation

The documentation is published at [restact.org/docs](https://restact.org/docs/). The same pages are in [`docs/`](docs/README.md):

| Section | Covers |
|---|---|
| [Get started](docs/start/introduction.md) | [introduction](docs/start/introduction.md), [install](docs/start/install.md), [quickstart](docs/start/quickstart.md) and [tutorial](docs/start/tutorial.md) |
| [Concepts](docs/concepts/overview.md) | verbs and objects, capabilities and budgets, identity and authority, discovery, language tiers |
| [Guides](docs/guides/javascript.md) | JavaScript, Python, Rust, object data, composition, authentication, lifecycle hooks, schedules, external calls, AI agents, [embedding](docs/building-applications.md) and [authoring verbs](docs/authoring-verbs.md) |
| [Operate](docs/operate/production.md) | production checklist, [Docker](docs/operate/docker.md), [storage](docs/operate/storage.md), observability, [performance](docs/operate/performance.md), troubleshooting |
| [Security](docs/architecture/security-model.md) | the threat model and known limitations, [limits](docs/project/limits.md) of the sandbox, [reporting a vulnerability](SECURITY.md) |
| [Reference](docs/reference/errors.md) | errors, features, WIT, conformance, plus the top-level references below |
| [HTTP API](docs/http-api.md) | every route, header and status |
| [The restact command line](docs/cli.md) | every `restact` command and flag |
| [Configuration](docs/configuration.md) | environment variables, security, the production checklist |
| [Authoring verbs](docs/authoring-verbs.md) | writing verbs in Rust, JavaScript and Python |
| [Building applications](docs/building-applications.md) | embedding restactd |
| [Architecture](docs/architecture.md) | how the host is put together; deeper pages in the [security model](docs/architecture/security-model.md), [request lifecycle](docs/architecture/request-lifecycle.md) and C4 views |
| [Development](docs/development.md) | building, testing, Docker, the [repository layout](docs/development.md#repository-layout) |
| [Project](docs/project/status.md) | status, FAQ and contributing |
| [Decisions](spec/decisions/README.md) | the architecture decision records, with a generated index |
| [Specification](https://github.com/restact/restact) | the draft, concepts and registries |

## Contributing

`make bootstrap` installs the toolchain, `cargo-component`, `wasm-tools` and the git hooks. `make help`
lists the targets, `make ci` runs most of the CI gates, `make smoke` runs the fast
black-box suite and `make suites` runs the rest.

A behavior change extends `scripts/spike-smoke.sh` and the conformance suite, and both must pass
on both executor backends. A non-obvious design decision gets an ADR. See
[Development](docs/development.md).

## Security

restactd treats every upload as hostile; the [security model](docs/architecture/security-model.md)
explains the design and [Configuration](docs/configuration.md#security) lists the defenses.

Report vulnerabilities privately through GitHub private vulnerability reporting (this repository's
Security tab), not in a public issue. If you cannot use GitHub, email security@restact.org.
[SECURITY.md](SECURITY.md) has the details.

## License

restactd is licensed under the [Apache License, Version 2.0](LICENSE). Contributions are accepted
under the same licence, with a `Signed-off-by:` line on every commit; see
[CONTRIBUTING.md](CONTRIBUTING.md).

Every release archive, the runners tarball and each container image carries `THIRD-PARTY-LICENSES.txt`,
which lists the licence of each third-party crate that artifact contains and the licence texts. The files
are generated from the locked dependency graphs and committed under [`release/notices/`](release/notices).
