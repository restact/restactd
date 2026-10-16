<img src="docs/images/restact-wordmark.png" width="320" height="64" alt="REST:ACT">

# REST:ACT

> Invoke sandboxed *functionality* over HTTP, not just operate on data.

**REST:ACT** extends REST so clients can upload and invoke sandboxed WebAssembly **verbs** over
plain HTTP, reusing the existing methods, status codes, and headers. A verb is to a noun what an
*action* is to a *resource*.

```http
GET  /v1/docs/123:wordCount     # a pure FUNCTION  - safe + cacheable
POST /v1/docs/123:summarize     # a side-effecting ACTION
GET  /v1/docs/123               # the object's DATA (the noun) - JSON
```

The verb is encoded after a `:` separator (Google AIP-136 style); the HTTP method carries the
safe/idempotent semantics. Every verb is a `wasm32-wasip2` component whose WIT world declares
exactly which host capabilities it may use - *deny-by-default, no ambient authority*. Verbs are
sandboxed, time- and memory-limited, metered against per-tenant quotas, compose under a single
shared budget, and, via the gated `object` capability, **act on the server-side data of the
object they're bound to** (read/write `this`, read up the tree, ACL- and scope-aware). They can also
**read their runs-as-caller** via the ambient `identity` capability (`subject`/`roles`/`scopes`/`claim`,
ADR-0027, ungated, like `log`). The threat
model is **untrusted, possibly malicious uploads from day one**.

This repository contains the Rust reference implementation of the protocol, whose specification is in [stackumi/restact-specs](https://github.com/stackumi/restact-specs).

## Why

**The bottom line is this: REST:ACT lets any website safely run programs written by strangers,
human or AI.**

Remember phones before the App Store? They did only what the manufacturer built in. Then Apple let
anyone write apps for them, and it worked, for one reason: every app starts with zero access and
has to ask for each thing it wants... your camera, your location, your photos. Websites are still
pre-2008 phones. REST:ACT is the App Store moment for the web: anyone can add a new ability to a
service, and just like an app, it starts with nothing and gets only what it's granted.

And this matters now because AI just made everyone an app developer. Millions of people can now ask
a chatbot to write a genuinely useful program, but until now, there's been no safe way to plug it
into someone else's service. REST:ACT is that substrate: a social network where your code runs when
others view your profile; user-defined functions uploaded to a database; custom capabilities pushed
to a remote MCP service.

So the next time you hear "users can't customize that," remember: REST:ACT is how they could. The
demo is one command away - see the [quick start](#quick-start).

**So what is REST:ACT, actually?** Nearly every app and website you use talks over something called
REST, a simple convention where every piece of data gets its own web address. REST:ACT extends it
with one move: an address can now hold not just data but a small program, called a *verb*, because
a noun is something a service *has*, and a verb is something it can *do*. Anyone can upload a verb,
and the service runs it inside WebAssembly, a sealed container invented so web browsers could
safely run code from total strangers, now doing the same job on the server. Each verb must declare
up front exactly what it needs, and it gets nothing else... no permission, no power. And every run
is metered like electricity: a fixed budget of computing time and memory, so even a hostile program
can't hog the machine - it simply gets cut off. That's what makes REST:ACT different from every
plugin system before it: those trusted the code and hoped for the best, while REST:ACT assumes
every upload might be malicious, and is built so that it doesn't matter.

## Quick start

```sh
./scripts/bootstrap.sh                        # install the toolchain (Rust + wasm tooling)
RESTACT_BUILTIN_SITE=1 cargo run -p restactd  # serve the site + API on http://127.0.0.1:8080
curl localhost:8080/healthz     # -> ok

# invoke the bootstrapped demo verb
curl -X POST --data-binary 'count w x y z' localhost:8080/v1/demo:run   # -> 4
```

A [`Makefile`](Makefile) wraps the common commands - `make help` lists them (`make build-all`,
`make run`, `make ci`, `make smoke`, ...). Or run it in a container, no toolchain needed:

```sh
make docker-build && make docker-run    # docker build -t restact:dev . &&
                                        # docker run --rm -p 8080:8080 -v restact-data:/data restact:dev
```

> ⚠️ **The default configuration is OPEN - no access control.** It binds `127.0.0.1` only and is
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

Deeper background: the conceptual model in [`concepts.md`](https://github.com/stackumi/restact-specs/blob/main/concepts.md), the normative
wire format in the [Internet-Draft](https://github.com/stackumi/restact-specs/blob/main/draft-byrd-restact-protocol-00.md), and the design
decisions in [`spec/decisions/`](spec/decisions/) (ADRs 0001–0054).

**Using an AI coding agent?** [`plugins/`](plugins/) ships two Agent-Skills plugins —
`restact-client` (drive any live REST:ACT server: discovery, auth, publishing verbs — and on Claude
Code, a bundled MCP server with live `mcp__restact__*` tools) and `restact-builder` (embed the
host, build verb-based apps, validate conformance) — installable in Claude Code (`/plugin
marketplace add stackumi/restactd`), Codex CLI, and Cursor ([`plugins/README.md`](plugins/README.md)).
See **[`DEMO.md`](DEMO.md)** for a live, human-runnable walkthrough: seed a real book library,
install `restact-client`, and watch an agent forge a new verb over MCP to answer a question no
existing tool can.

## Repository layout

| Path | What |
|---|---|
| [`spec/decisions/`](spec/decisions/) | The ADRs. The protocol specification lives in [stackumi/restact-specs](https://github.com/stackumi/restact-specs). |
| [`wit/`](wit/) | The frozen `rest-act:plugin@0.1.0` WIT world - the host/guest contract. |
| [`openapi/`](openapi/) | The `x-restact` OpenAPI 3.1 extension for describing verbs + its schema. |
| [`host/`](host/) | Rust reference server (axum + Wasmtime): management + invocation planes. |
| [`sdk/`](sdk/) | Guest SDK guidance for writing verbs (Rust first). |
| [`examples/`](examples/) | Sample verbs - `:wordCount`, `:summarize`, [`render-html`](examples/render-html/) (renders these docs from object data), and the security-spine demos. |
| [`conformance/`](conformance/) | Black-box conformance suite for any compliant server. |
| [`mcp/`](mcp/) | verbsmith, the MCP bridge: exposes a REST:ACT host's verbs as MCP tools and its objects as MCP resources ([`mcp/CLAUDE.md`](mcp/CLAUDE.md)). |
| [`site/`](site/) | Website + interactive playground (opt-in, `RESTACT_BUILTIN_SITE=1` — `make run` sets it): author, deploy, and load/edit verbs, and browse/seed object data - a full build-and-test loop. |
| [`scripts/`](scripts/) | Bootstrap, builds, and the black-box test suites. |
| [`plugins/`](plugins/) | AI-agent skills (Claude Code plugin marketplace + Codex/Cursor `.agents/skills`). |
| [`Makefile`](Makefile) | Consolidated commands (`make help`) - build, run, test, CI gates, Docker. |
| [`Dockerfile`](Dockerfile) | Multi-stage build of a slim, non-root container image of the host. |

## Status

Phases 1–6 are substantially complete: a security-aware reference spike, the Internet-Draft, the
frozen WIT contract (`rest-act:plugin@0.1.0`) and `x-restact` OpenAPI extension, a feature-complete
reference host (addressing/resolution, RFC 9457 errors, discovery, durable content-addressed
storage, OIDC/JWKS bearer-token verification (RS256/ES256, plus HS256 + trusted-header) with a MOO
policy + runs-as-caller, per-call capability
attenuation, per-tenant quotas, the `:verb/{code,policy,meta}` management plane, conditional
requests, idempotency, async operations, a generated OpenAPI 3.1 document of the live surface at
`GET /openapi.json` ([ADR-0054](spec/decisions/0054-discovery-advertised-openapi.md)), and a
pluggable `Executor` seam with a process-isolation backend), a black-box conformance suite that
passes on **both** executor backends, a server-side
**JavaScript verb tier** interpreted by an embedded QuickJS runner
([ADR-0024](spec/decisions/0024-js-scripting-embed-interpret.md)), and an interactive website. The
gated **object-data capability**
([ADR-0023](spec/decisions/0023-object-data-capability.md)) lets verbs read and write the data of
the object they're bound to (`get`/`set`/`get-at`) and exposes a minimal data plane, dogfooded by
rendering this project's own docs through a sandboxed verb (`docs/<name>:renderHTML`; see
[`/docs.html`](site/docs.html), which needs `RESTACT_BUILTIN_SITE=1`). The ambient
**caller-identity capability**
([ADR-0027](spec/decisions/0027-caller-identity-capability.md)) lets a verb read its runs-as-caller
(`subject`/`roles`/`scopes`/`claim`) across all three tiers, for audit and per-user data. Remaining
deferred work is tracked as [GitHub issues](https://github.com/stackumi/restactd/issues).

## Key design choices

- **URL convention:** AIP-136 colon separator (`/resource/{id}:verb`).
- **Runtime:** Wasmtime (WASI 0.2 Component Model), Cranelift, epoch interruption + fuel + memory limits.
- **Trust model:** untrusted end-user uploads from day one (sandbox + quotas + 3-party authority).
- **Portability:** an `Executor` seam lets the same verb run in-process or on a cloud sandbox.

## Contributing

Tests are the source of truth - extend [`scripts/spike-smoke.sh`](scripts/) (fast, local) and the
[conformance suite](conformance/) when you change observable behavior; both must stay green on both
executor backends. Record non-obvious design decisions as an [ADR](spec/decisions/). See
[docs/development.md](docs/development.md) for the full workflow and conventions.

## License

Provisionally `Apache-2.0 OR MIT` (to be confirmed before public release).
