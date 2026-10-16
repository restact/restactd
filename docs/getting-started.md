# Getting Started

This guide takes you from a fresh checkout to invoking your own sandboxed verb over HTTP. It
should take about ten minutes.

> **What you're building toward.** REST:ACT lets clients invoke sandboxed WebAssembly *verbs*
> over plain HTTP: `GET /v1/obj:fn` for a pure function and `POST /v1/obj:action` for a
> side-effecting action. By the end of this guide you'll have uploaded a verb and called it.

## Prerequisites

- A Unix-like environment (macOS or Linux). The host binds `127.0.0.1:8080` by default.
- [`rustup`](https://rustup.rs) — everything else is installed by the bootstrap script.
- `curl` for talking to the running host.
- *(Optional)* `cargo-component` if you want to build the JavaScript runner locally and enable the
  server-side `text/javascript` verb tier (`./scripts/build-js-runner.sh`; see
  [Authoring Verbs](authoring-verbs.md)).

## 1. Install the toolchain

```sh
./scripts/bootstrap.sh
```

This is idempotent. It pins the Rust toolchain from
[`rust-toolchain.toml`](../rust-toolchain.toml) (the pinned version + the `wasm32-wasip2` target), installs the
WebAssembly component tooling (`wasm-tools`, `cargo-component`, `wac`, `wkg`), and the RFC authoring
tooling. See [Development](development.md#toolchain) for what each tool is for and the known
gotchas.

## 2. Build and run the host

```sh
./scripts/build-examples.sh      # builds the demo verb (needs cargo-component)
cargo build -p restactd
cargo run   -p restactd          # serves the API on http://127.0.0.1:8080
```

The host registers the `demo:run` verb at startup only if the demo component exists at
`examples/demo/target/wasm32-wasip1/release/demo.wasm` (override the path with
`RESTACT_DEMO_WASM`). Without it the host still starts, with no `demo:run`, and §3 returns `404`.

> Shortcuts: `make build && make run` builds and serves the API, and adds the built-in site
> (`RESTACT_BUILTIN_SITE=1`, ADR-0106 — a bare `cargo run` above does not). `make docker-run`
> (after `make docker-build`) runs it in a container, also with the site on, with no local
> toolchain. See
> [Development → Make targets](development.md#make-targets) and [→ Docker](development.md#docker).

In another terminal, confirm it's up:

```sh
curl localhost:8080/healthz          # -> ok
```

> Only one instance can bind the port at a time. Before restarting, stop the one listening on
> it: `lsof -tiTCP:8080 -sTCP:LISTEN | xargs -r kill` (kill by port, not by binary path — a
> `pkill -f` on the binary name takes down every restactd on the machine).

> ⚠️ **The default configuration is OPEN — no access control.** With no `RESTACT_JWT_SECRET`
> set, every request is the `anonymous` principal and any caller can upload, replace, re-policy,
> or delete any verb. This is intentional for the local demo (it binds localhost only). **Never
> expose a host beyond localhost without reading [Configuration → Security](configuration.md#security).**

## 3. Invoke a verb

With the demo component built (§2), the host bootstraps a multi-mode demo verb. Try a pure function-style call (the demo accepts a
small command language: `count`, `echo`, `log`, `loop`, `grow`, `call`):

```sh
curl -X POST --data-binary 'count w x y z' localhost:8080/v1/demo:run   # -> 4
curl -X POST --data-binary 'echo hello'     localhost:8080/v1/demo:run   # -> hello
```

The sandbox is real. These are *supposed* to fail, and they fail safely:

```sh
# Tries to allocate 100 MB -> 507 (memory limit)
curl -i -X POST --data-binary 'grow 100' localhost:8080/v1/demo:run
# Infinite loop -> 429 (fuel/compute limit)
curl -i -X POST --data-binary 'loop'     localhost:8080/v1/demo:run
```

## 4. Upload your own verb

You can deploy a compiled component via the management plane. The examples build with
`cargo-component` (see [Authoring Verbs](authoring-verbs.md)); here we reuse the prebuilt demo
component to show the upload + invoke loop:

```sh
DEMO=examples/demo/target/wasm32-wasip1/release/demo.wasm   # build with: (cd examples/demo && cargo component build --release)

# Deploy under a route id. ?kind=function makes it a safe, cacheable GET verb.
curl -X POST --data-binary @"$DEMO" \
  'localhost:8080/v1/modules?verb=text:wc&kind=function'        # -> 201 Created

# Invoke it. A function is a GET; input can come from the body or ?input=.
curl -X GET --data-binary 'count a b c d e' localhost:8080/v1/text:wc   # -> 5
curl -X GET 'localhost:8080/v1/text:wc?input=count%20a%20b'             # -> 2
```

The taxonomy is enforced: a `POST` to a function (or a `GET` to an action) returns `405`. See
[HTTP API → Verb taxonomy](http-api.md#verb-taxonomy).

### Bound verbs and inheritance

A verb can bind to an entity pattern (`{id}`), a collection, or the service root, and resolution
walks *up* the path hierarchy:

```sh
# Entity-bound: matches docs/42:wc, docs/anything:wc, ...
curl -gX POST --data-binary @"$DEMO" 'localhost:8080/v1/modules?verb=docs/{id}:wc&kind=function'
curl -gX GET --data-binary 'echo bound-ok' localhost:8080/v1/docs/42:wc      # -> bound-ok

# An ancestor verb resolves for descendants too:
curl -X POST --data-binary @"$DEMO" 'localhost:8080/v1/modules?verb=docs:ping&kind=function'
curl -X GET --data-binary 'echo ok' localhost:8080/v1/docs/42:ping           # -> ok (resolved on docs)
```

> **`curl` + `{id}`:** pass `-g` (globoff) or URL-encode the braces as `%7Bid%7D`, or curl's glob
> expansion mangles the path.

## 5. Inspect what a host supports

Verbs are *self-describing*. Never guess — ask:

```sh
curl localhost:8080/.well-known/restact          # discovery: features, verbs, limits, call graph
curl -i -X OPTIONS localhost:8080/v1/text:wc      # methods + accepted source languages for this verb
curl localhost:8080/v1/text:wc/meta              # owner, kind, limits, declared capabilities
curl localhost:8080/v1/text:wc/policy            # the authorization policy
curl localhost:8080/v1/text:wc/code              # the (effective) code
```

See [HTTP API](http-api.md) for the full surface, including conditional requests, idempotency
keys, and async operations.

## Next steps

- **Write a real verb** → [Authoring Verbs](authoring-verbs.md)
- **Understand the moving parts** → [Architecture](architecture.md)
- **Secure a deployment** → [Configuration](configuration.md)
- **The conceptual model and the protocol grammar** → [`concepts.md`](https://github.com/stackumi/restact-specs/blob/main/concepts.md)
