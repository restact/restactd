# REST/ACT

> Invoke sandboxed *functionality* over HTTP — not just operate on data.

**REST/ACT** extends REST so clients can upload and invoke sandboxed WebAssembly **verbs** over
plain HTTP, reusing the existing methods, status codes, and headers. A verb is to a noun what an
*action* is to a *resource*.

```http
GET  /v1/docs/123:wordCount     # a pure FUNCTION  — safe + cacheable
POST /v1/docs/123:summarize     # a side-effecting ACTION
GET  /v1/docs/123               # the object's DATA (the noun) — JSON
```

The verb is encoded after a `:` separator (Google AIP-136 style); the HTTP method carries the
safe/idempotent semantics. Every verb is a `wasm32-wasip2` component whose WIT world declares
exactly which host capabilities it may use — *deny-by-default, no ambient authority*. Verbs are
sandboxed, time- and memory-limited, metered against per-tenant quotas, compose under a single
shared budget, and — via the gated `object` capability — **act on the server-side data of the
object they're bound to** (read/write `this`, read up the tree, ACL- and scope-aware). They can also
**read their runs-as-caller** via the ambient `identity` capability (`subject`/`roles`/`scopes`/`claim`,
ADR-0027 — ungated, like `log`). The threat
model is **untrusted, possibly malicious uploads from day one**.

This repository contains the protocol specification **and** a Rust reference implementation.

## Why

AI now lets non-experts author code. REST/ACT is the substrate for safely accepting and running
that code: a social network where your code runs when others view your profile; user-defined
functions uploaded to a database; custom capabilities pushed to a remote MCP service.

## Quick start

```sh
./scripts/bootstrap.sh          # install the toolchain (Rust + wasm tooling)
cargo run -p restact-host       # serve the site + API on http://127.0.0.1:8080
curl localhost:8080/healthz     # -> ok

# invoke the bootstrapped demo verb
curl -X POST --data-binary 'count w x y z' localhost:8080/v1/demo:run   # -> 4
```

A [`Makefile`](Makefile) wraps the common commands — `make help` lists them (`make build-all`,
`make run`, `make ci`, `make smoke`, …). Or run it in a container, no toolchain needed:

```sh
make docker-build && make docker-run    # docker build -t restact:dev . &&
                                        # docker run --rm -p 8080:8080 -v restact-data:/data restact:dev
```

> ⚠️ **The default configuration is OPEN — no access control.** It binds `127.0.0.1` only and is
> meant for local use. **Do not expose a host beyond localhost** without reading
> [docs/configuration.md → Security](docs/configuration.md#security).

Full walkthrough: **[docs/getting-started.md](docs/getting-started.md)**.

## Documentation

| Doc | What |
|---|---|
| [Getting Started](docs/getting-started.md) | Install, run, upload and invoke your first verb. |
| [Architecture](docs/architecture.md) | Components, host internals, execution & capability model. |
| [Authoring Verbs](docs/authoring-verbs.md) | Write a verb in Rust, or in JavaScript (server-side, no toolchain); acting on object data; composition. |
| [HTTP API](docs/http-api.md) | The wire surface: invocation, management, data plane, discovery, errors, async. |
| [Configuration](docs/configuration.md) | Every environment variable, security posture, prod checklist. |
| [Development](docs/development.md) | Build, run, test, conventions, how to extend the host. |

Deeper background: the conceptual model in [`spec/concepts.md`](spec/concepts.md), the normative
wire format in the [Internet-Draft](spec/draft-byrd-restact-protocol-00.md), and the design
decisions in [`spec/decisions/`](spec/decisions/) (ADRs 0001–0024).

## Repository layout

| Path | What |
|---|---|
| [`spec/`](spec/) | Protocol specification (Internet-Draft), `concepts.md`, ADRs, registries. |
| [`wit/`](wit/) | The frozen `rest-act:plugin@0.1.0` WIT world — the host/guest contract. |
| [`openapi/`](openapi/) | The `x-restact` OpenAPI 3.1 extension for describing verbs + its schema. |
| [`host/`](host/) | Rust reference server (axum + Wasmtime): management + invocation planes. |
| [`sdk/`](sdk/) | Guest SDK guidance for writing verbs (Rust first). |
| [`examples/`](examples/) | Sample verbs — `:wordCount`, `:summarize`, [`render-html`](examples/render-html/) (renders these docs from object data), and the security-spine demos. |
| [`moo-demo/`](moo-demo/) | **A multiplayer MOO running natively on REST/ACT** — a playable showcase: every object a noun, players author sandboxed JS/Python verbs while it runs, presence pushed over SSE, and "your code runs when I look at you" reactive profiles. See its [philosophy](moo-demo/README.md#why-this-matters-the-philosophy) + [feature-coverage map](moo-demo/COVERAGE.md). |
| [`conformance/`](conformance/) | Black-box conformance suite for any compliant server. |
| [`site/`](site/) | Website + interactive playground (served by the host): author, deploy, and load/edit verbs, and browse/seed object data — a full build-and-test loop. |
| [`scripts/`](scripts/) | Bootstrap, builds, and the black-box test suites. |
| [`Makefile`](Makefile) | Consolidated commands (`make help`) — build, run, test, CI gates, Docker. |
| [`Dockerfile`](Dockerfile) | Multi-stage build of a slim, non-root container image of the host. |

## Status

Phases 1–6 are substantially complete: a security-aware reference spike, the Internet-Draft, the
frozen WIT contract (`rest-act:plugin@0.1.0`) and `x-restact` OpenAPI extension, a feature-complete
reference host (addressing/resolution, RFC 9457 errors, discovery, durable content-addressed
storage, OIDC/JWKS bearer-token verification (RS256/ES256, plus HS256 + trusted-header) with a MOO
policy + runs-as-caller, per-call capability
attenuation, per-tenant quotas, the `:verb/{code,policy,meta}` management plane, conditional
requests, idempotency, async operations, and a pluggable `Executor` seam with a process-isolation
backend), a black-box conformance suite that passes on **both** executor backends, a server-side
**JavaScript verb tier** interpreted by an embedded QuickJS runner
([ADR-0024](spec/decisions/0024-js-scripting-embed-interpret.md)), and an interactive website. The
gated **object-data capability**
([ADR-0023](spec/decisions/0023-object-data-capability.md)) lets verbs read and write the data of
the object they're bound to (`get`/`set`/`get-at`) and exposes a minimal data plane — dogfooded by
rendering this project's own docs through a sandboxed verb (`docs/<name>:renderHTML`; see
[`/docs.html`](site/docs.html)). The ambient **caller-identity capability**
([ADR-0027](spec/decisions/0027-caller-identity-capability.md)) lets a verb read its runs-as-caller
(`subject`/`roles`/`scopes`/`claim`) across all three tiers, for audit and per-user data. Remaining
deferred work is catalogued in [`DEFERRED.md`](DEFERRED.md).

## Key design choices

- **URL convention:** AIP-136 colon separator (`/resource/{id}:verb`).
- **Runtime:** Wasmtime (WASI 0.2 Component Model), Cranelift, epoch interruption + fuel + memory limits.
- **Trust model:** untrusted end-user uploads from day one (sandbox + quotas + 3-party authority).
- **Portability:** an `Executor` seam lets the same verb run in-process or on a cloud sandbox.

## Contributing

Tests are the source of truth — extend [`scripts/spike-smoke.sh`](scripts/) (fast, local) and the
[conformance suite](conformance/) when you change observable behavior; both must stay green on both
executor backends. Record non-obvious design decisions as an [ADR](spec/decisions/). See
[docs/development.md](docs/development.md) for the full workflow and conventions.

## License

Provisionally `Apache-2.0 OR MIT` (to be confirmed before public release).
