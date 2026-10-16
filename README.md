<img src="docs/images/restact-wordmark.png" width="320" height="64" alt="REST:ACT">

# restactd

restactd is the reference server for [REST:ACT](https://github.com/stackumi/restact-specs), a
protocol that lets HTTP clients upload small WebAssembly programs, called verbs, and call them at
a URL. It is written in Rust and runs each call in Wasmtime under fuel, memory and time limits.

[Quick start](#quick-start) · [Documentation](docs/README.md) · [Specification](https://github.com/stackumi/restact-specs) · [Agent plugins](plugins/README.md)

```http
GET  /v1/greeter:hello?input=Ada    # a function: called with GET, cannot change state
POST /v1/pages/home:visit           # an action: called with POST, may write data
GET  /v1/pages/home                 # the data stored on the object pages/home, as JSON
```

There is no tagged release yet and the HTTP surface may change. The WIT package
`rest-act:plugin@0.1.0` is frozen; new host capabilities arrive as new interfaces. The motivation
is in [The problem](https://github.com/stackumi/restact-specs#the-problem) and
[Compared with other approaches](https://github.com/stackumi/restact-specs#compared-with-other-approaches)
in the specification repository.

## Quick start

### Build from source

You need `rustup`, `git` and `curl`. The checkout pins Rust 1.99.0 and the `wasm32-wasip2` target
in `rust-toolchain.toml`, and `cargo-component` builds the JavaScript runner.

```sh
git clone https://github.com/stackumi/restactd
cd restactd
rustup toolchain install                 # the pinned toolchain from rust-toolchain.toml
cargo install cargo-component --locked
make build-js-runner                     # the JavaScript verb tier
cargo run -p restactd                    # serves http://127.0.0.1:8080
```

In a second terminal:

```sh
curl localhost:8080/healthz              # ok
```

The first build compiles Wasmtime and takes a few minutes. Startup prints `warning:` lines for
example verbs that are not built, which is expected. `make build-all` adds the Python runner and
the example verbs, and `make run` also serves a browser playground at
`http://127.0.0.1:8080/playground.html`.

### Run with Docker

<!-- TODO(stackumi/restactd#357): lead with docker run -p 127.0.0.1:8080:8080 -v restact-data:/data ghcr.io/stackumi/restactd:latest once public -->
*A published image is coming soon. Until then, build it from a checkout.*

```sh
git clone https://github.com/stackumi/restactd
cd restactd
make docker-build                        # ghcr.io/stackumi/restactd:dev, with JavaScript and Python
make docker-run PORT=127.0.0.1:8080      # data persists in the restact-data volume
```

`PORT=127.0.0.1:8080` keeps the port on loopback. Plain `make docker-run` publishes an
unauthenticated server on every interface.

With no authentication configured every caller is anonymous and may deploy, replace or delete any
verb. The default bind address keeps that to your machine. Read
[Security](docs/configuration.md#security) before exposing a host.

## Deploy and call a verb

Upload a JavaScript function and call it:

```sh
cat > hello.js <<'EOF'
function invoke(input) {
  return `Hello, ${input || "world"}!`;
}
EOF
curl -X POST --data-binary @hello.js \
  'localhost:8080/v1/modules?verb=greeter:hello&kind=function&lang=text/javascript'
curl 'localhost:8080/v1/greeter:hello?input=Ada'      # Hello, Ada!
```

`kind=function` makes the verb a function: callers use GET (a POST returns `405`) and the host
refuses any write it attempts. The `lang=` parameter selects the language; the request's
`Content-Type` does not.

An action bound to every object under `pages/` can write that object's data:

```sh
cat > visit.js <<'EOF'
function invoke(input) {
  const n = Number(obj.get("visits") ?? 0) + 1;
  obj.set("visits", String(n));
  return { visits: n };
}
EOF
curl -g -X POST --data-binary @visit.js \
  'localhost:8080/v1/modules?verb=pages/{id}:visit&kind=action&lang=text/javascript'
curl -X POST localhost:8080/v1/pages/home:visit       # {"visits":1}
curl -X POST localhost:8080/v1/pages/home:visit       # {"visits":2}
curl localhost:8080/v1/pages/home                     # {"visits":"2"}
```

`pages/{id}` binds the verb to every object under `pages/`. Inside the verb, `obj` is the object
the URL names, and its writes are that object's data, readable with a plain GET. `-g` stops curl
from expanding `{id}`. Verb names are camelCase.

A verb that never returns is cut off:

```sh
echo 'function invoke(input) { while (true) {} }' > spin.js
curl -X POST --data-binary @spin.js \
  'localhost:8080/v1/modules?verb=greeter:spin&kind=function&lang=text/javascript'
curl -i localhost:8080/v1/greeter:spin                # HTTP/1.1 429 ... "restact_code":"cpu-budget"
```

Three endpoints show what the host serves:

```sh
curl localhost:8080/.well-known/restact   # features, languages, default limits, verbs
curl localhost:8080/openapi.json          # OpenAPI 3.1 of the live surface
curl localhost:8080/v1                    # the objects you can read
```

More in [Getting started](docs/getting-started.md) and the [HTTP API](docs/http-api.md).

## Verb languages

| Language | Upload with | Needs |
|---|---|---|
| JavaScript | `lang=text/javascript` | the JS runner: `make build-js-runner`, or the Docker image |
| Python | `lang=text/x-python` | the Python runner: `make build-py-runner`, or the Docker image |
| Rust with `restact-sdk` | a compiled `.wasm` | plain `cargo build --target wasm32-wasip2`, no runner |
| Any toolchain that emits WASI 0.2 components against `wit/` | a compiled `.wasm` | no runner |

A compiled component is uploaded without `lang=`:

```sh
cargo build --release --target wasm32-wasip2 --manifest-path examples/word-count-sdk/Cargo.toml
curl -X POST --data-binary @examples/word-count-sdk/target/wasm32-wasip2/release/word_count_sdk.wasm \
  'localhost:8080/v1/modules?verb=text:wordCount&kind=function'
curl 'localhost:8080/v1/text:wordCount?input=one%20two%20three'    # 3
```

See [JavaScript](docs/authoring-verbs.md#javascript-server-side-no-toolchain),
[Python](docs/authoring-verbs.md#python-server-side-no-toolchain),
[Rust](docs/authoring-verbs.md#authoring-in-rust-the-reference-path) and
[other languages](docs/authoring-verbs.md#language-agnostic-uploads) in the authoring guide, plus
[`sdk/README.md`](sdk/README.md) and [`examples/README.md`](examples/README.md).

## How it works

- A verb is addressed as `/v1/<object>:<verb>`. GET calls a function and POST calls an action.
- Each call gets its own Wasmtime store with a fuel budget, an epoch deadline and a memory cap. The
  defaults are 200,000,000 fuel, 2 s and 32 MiB; exceeding them returns `429`, `408` or `507`. A
  per-verb request for more is clamped to the `RESTACT_MAX_VERB_*` ceilings.
- A verb can reach only the `rest-act:plugin@0.1.0` interfaces its WIT world imports, and none of
  them gives network access. Any other import is refused at upload with `403 disallowed-import`.
- A verb runs as its caller. Its `object` reads and writes pass the same ACL checks as the
  caller's own requests.
- Calls to other verbs, declared with `?calls=`, share the caller's one budget.
- Optional features are advertised as tokens in the discovery document. A verb that needs a feature
  the host lacks gets `501`.

See [Architecture](docs/architecture.md) and the specification's
[concepts](https://github.com/stackumi/restact-specs/blob/main/concepts.md).

## Configuration

The defaults, as printed in the startup log:

| Setting | Default | Change with |
|---|---|---|
| Listen address | `127.0.0.1:8080` | `RESTACT_BIND` |
| Storage | in memory, lost on exit | `RESTACT_DATA_DIR`, or `RESTACT_DATABASE_URL` with `--features postgres` |
| Authentication | none | `RESTACT_JWT_SECRET`, or `RESTACT_OIDC_ISSUER` + `RESTACT_OIDC_JWKS_URL` + `RESTACT_OIDC_AUDIENCE` |
| Process isolation | off | `RESTACT_ISOLATION=process` (needs a data directory or database) |
| Built-in site | off | `RESTACT_BUILTIN_SITE=1` |
| MCP endpoint | off | `RESTACT_MCP=1` |
| JavaScript and Python tiers | on when the runner file exists | `RESTACT_JS_RUNNER_WASM`, `RESTACT_PY_RUNNER_WASM` |

Every variable is listed in [Configuration](docs/configuration.md#environment-variables).

## Running in production

The Docker image runs as a non-root user (uid 10001), binds `0.0.0.0:8080` inside the container,
keeps data in the `/data` volume and has a `HEALTHCHECK` on `/healthz`. The build arguments
`WITH_JS` and `WITH_PY` are on by default and `WITH_PG` is off; `make docker-build-core` omits the
scripting tiers and `make docker-build-pg` adds the PostgreSQL backend.

`/healthz` is the liveness probe and `/readyz` the readiness probe; it checks the store. Several
nodes can share one PostgreSQL database through `RESTACT_DATABASE_URL`. See the
[production checklist](docs/configuration.md#production-checklist) and
[Docker](docs/development.md#docker).

## AI agents and MCP

For Claude Code, install the plugins from the marketplace in this repository:

```
/plugin marketplace add stackumi/restactd
/plugin install restact-client@restact
/plugin install restact-builder@restact
```

For Codex CLI and Cursor:

```sh
./plugins/install-skills.sh --plugin restact-client --project /path/to/project
```

[`verbsmith`](mcp/README.md) is a stdio MCP server that exposes any REST:ACT server's verbs as
tools. Setting `RESTACT_MCP=1` mounts a Streamable HTTP MCP endpoint at `/mcp` on restactd itself;
it is described in [ADR-0093](spec/decisions/0093-remote-mcp-facet.md).

## Demos

[`DEMO.md`](DEMO.md) walks through an agent writing and deploying a verb over MCP against a book
library. `make tabularasa` starts a host with presentation verbs, where a generic client renders UI
documents that verbs return; see [`demo/tabularasa/README.md`](demo/tabularasa/README.md). Hosted
demos and projects are listed in the
[specification README](https://github.com/stackumi/restact-specs#demos-and-projects).

## Embedding restactd

restactd is also a Rust library. Your own server adds native verbs and routes with
`HostBuilder::register_native_verb` and `register_route`, calls `restactd::run(builder)`, and keeps
every environment variable. The crate is not on crates.io (`publish = false`), so depend on it by
git or path. See [Building applications](docs/building-applications.md).

## Conformance

`conformance/` tests any REST:ACT server over HTTP and runs only the checks for the features that
server advertises. `make conformance` runs it against restactd on both executor backends, and
[`conformance/README.md`](conformance/README.md) covers pointing it at another server.

## Documentation

| Document | Covers |
|---|---|
| [Getting started](docs/getting-started.md) | the first run, step by step |
| [Authoring verbs](docs/authoring-verbs.md) | writing verbs in Rust, JavaScript and Python |
| [HTTP API](docs/http-api.md) | every route, header and status |
| [Configuration](docs/configuration.md) | environment variables, security, the production checklist |
| [Building applications](docs/building-applications.md) | embedding restactd |
| [Architecture](docs/architecture.md) | how the host is put together |
| [Development](docs/development.md) | building, testing, Docker |
| [Decisions](spec/decisions/README.md) | the architecture decision records, with a generated index |
| [Specification](https://github.com/stackumi/restact-specs) | the draft, concepts and registries |

## Repository layout

| Path | Contents |
|---|---|
| `host/` | the `restactd` server crate |
| `wit/` | the WIT worlds verbs are written against |
| `sdk/` | `restact-sdk`, the Rust SDK for verbs |
| `examples/` | example verbs and the JavaScript and Python runner components |
| `site/` | the built-in static site and playground |
| `conformance/` | the black-box conformance suite |
| `mcp/` | the verbsmith MCP bridge |
| `plugins/` | agent skills for Claude Code, Codex and Cursor |
| `openapi/` | the `x-restact` OpenAPI extension schema and examples |
| `demo/` | demo applications |
| `spec/decisions/` | architecture decision records |
| `scripts/` | black-box test suites and build scripts |
| `Makefile`, `Dockerfile` | the build, test and image entry points |

## Contributing

`make bootstrap` installs the toolchain, `cargo-component`, `wasm-tools`, `wac`, `wkg` and the git
hooks. `make help` lists the targets, `make ci` runs the full gate set, `make smoke` runs the fast
black-box suite and `make suites` runs the rest.

A behaviour change extends `scripts/spike-smoke.sh` and the conformance suite, and both must pass
on both executor backends. A non-obvious design decision gets an ADR. See
[Development](docs/development.md).

## Security

restactd treats every upload as hostile; [Configuration](docs/configuration.md#security) lists the
defenses.

<!-- TODO(stackumi/restactd#357): private vulnerability reporting channel -->
*A private reporting channel will be listed here before the first public release.*

## License

<!-- TODO(stackumi/restactd#357): add LICENSE -->
*No license file yet. The crates declare `Apache-2.0 OR MIT`, not yet final.*
