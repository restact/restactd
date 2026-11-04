# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

First public release of restactd, the reference host for the REST:ACT protocol, with the `restact` client, the `restact mcp` bridge, the Rust SDK, the conformance runner and the agent plugins. The project is pre-1.0 and the HTTP surface may still change.

### Added

- A client calls a function with `GET /v1/<object>:<verb>` and an action with `POST /v1/<object>:<verb>`, reads and writes an object's data with `GET` and `PUT /v1/<object>`, and learns what a server offers from the discovery document at `/.well-known/restact`. Discovery and `/openapi.json` list only the verbs the caller may read, invoke or manage. Errors are problem documents. Optional features are advertised in discovery and a client uses only what it finds there. A long action can run asynchronously when the client sends `Prefer: respond-async`, and a presentation verb returns a declarative UI document (`application/vnd.restact.ui+json`) that a client renders. The host serves a generated OpenAPI 3.1 document of its live surface at `/openapi.json` and can merge an operator-written base document into it.
- The reference host, `restactd`, is written in Rust. Each call runs in Wasmtime with 200,000,000 fuel, 2 seconds of wall-clock time and 32 MiB of memory by default. A verb can ask for more at deploy time, up to the operator's ceilings. A call that runs out of fuel ends with `429`, one that runs out of time with `408`, and one that runs out of memory with `507`. Calls compose under one shared budget and run as the caller unless the verb is deployed to run as its owner. Two executor backends are available, in-process and a per-request worker process (`RESTACT_ISOLATION=process`).
- Verbs come in three tiers. A WebAssembly component for `wasm32-wasip2` can come from any toolchain that targets the published WIT package. JavaScript verbs are uploaded as source and interpreted by a shared QuickJS runner component, and Python verbs by a shared monty runner component, with no per-upload compilation. Both runners ship in the host archive. A verb can declare input and output schemas that discovery and the OpenAPI document carry, and a caller with write access to a verb can read its history and roll it back over HTTP.
- A verb reaches only the interfaces it imports. `identity` reads the caller. `object` reads and writes the data of the object the verb is bound to and of other objects by path, and runs a paged, ACL-filtered `query`. `compose` calls another verb, `event` publishes to a topic, and `llm` asks for one bounded model completion through an owner-governed connector. A JavaScript or Python verb is granted `llm` only on a host that offers `llm-connector`. No interface opens a socket. Outbound calls go only to destinations on the operator's allowlist, with credentials held by the host.
- Object data is a noun of its own. Properties can hold any JSON value, objects inherit properties and carry a per-object policy, accessor verbs (`:get`, `:list`, `:update`, `:set`, `:create`, `:delete`) can take over an object's reads and writes, and binary values are stored as content-addressed blobs. The data plane supports conditional requests with `ETag`, a `null` member in a `PUT` removes a property, and objects can fire lifecycle hooks (`onCreate`, `onChange`, `onDelete`). Schedules and topic subscriptions are registered as resources, events stream over server-sent events, and an optional consistency mode commits a call's writes together.
- The filesystem backend is durable, holds an exclusive lock on its data directory and supports checkpoints. The PostgreSQL backend, in the `-full` build, lets several nodes share one database and refuses plaintext connections unless an operator opts in. Without either, data lives in memory. `restactd checkpoint` and `restactd restore` snapshot and replace a filesystem store, `restactd reown` moves one subject's verbs and objects to another, `restactd audit ancestry` reports claimed ancestors and orphaned definitions, and `restactd healthcheck` probes `/healthz` or `/readyz` for a container health check.
- Authentication accepts HS256 bearer tokens, OIDC with JWKS verification (RS256 and ES256) and a trusted identity header for a proxy that sets one. Once any of them is configured, an anonymous caller cannot deploy or manage verbs or write object data directly. Reads and public actions stay open, and an action deployed to run as its owner can still write on an anonymous caller's behalf. Roles, scopes, groups and claims reach verbs through `identity`, and a delegation model covers sub-tokens, grants and token exchange. `restactd token mint` signs an HS256 token with the `RESTACT_JWT_SECRET` in its environment.
- The host checks the `Host` header against an allowlist, refuses cross-origin requests for unsafe methods and `/mcp`, cuts off slow request bodies, and binds to loopback by default. Operators can set per-tenant quotas and an object cap per owner, turn on an access log, and probe `/healthz` and `/readyz`. The `-full` build adds OpenTelemetry export and an OpenBao secrets backend.
- The `restact` command line client keeps named server contexts, deploys, calls and removes verbs, reads and writes object data, lists what a server holds, follows events, shows a verb's history and rolls it back, and runs admin operations.
- `restact mcp` is an MCP server over stdio or Streamable HTTP that turns a server's discovered verbs into tools, with built-in deploy, admin and blob tools. The host can also mount an MCP endpoint at `/mcp` with `RESTACT_MCP=1`.
- The `restact-sdk` Rust crate lets a verb be written as a trait implementation and built with plain `cargo build --target wasm32-wasip2`. The repository has example verbs in Rust, JavaScript and Python, and editor types for script verbs.
- restactd is also a Rust library. A server that embeds it adds native verbs and custom HTTP routes with `HostBuilder::register_native_verb` and `register_route`. The crate is not on crates.io, so depend on it by git URL or path.
- `restact-client` and `restact-builder` are Claude Code plugins in this repository's marketplace, and the same skills install for Codex CLI and Cursor.
- `restact-conformance` is a black-box test runner. It reads a server's discovery document and checks the required behavior plus each optional feature the server advertises, against any compliant server.
- Each release publishes archives of `restactd`, `restactd-full`, `restact` and `restact-conformance` for Linux (x86-64 and arm64) and Apple-silicon macOS, a runners archive, a documentation archive, `checksums.txt`, and slim and `-full` container images at `ghcr.io/stackumi/restactd`.
- restactd is licensed under Apache-2.0, and contributions need a Developer Certificate of Origin sign-off.
- U+0000 is refused on every write, on every store (ADR-0140). A string or member name holding it in a property value, a JSON request body, a property name, an object path or a deploy parameter is `400` `invalid-input` (`invalid-input` in a verb), a URL path containing `%00` is `400` on every method, and a grant is refused for a credential whose roles, groups, scopes or claims hold it. All three stores refuse it the same way. A U+0000 in an async operation's recorded error is shown as U+FFFD. Data a store already holds keeps loading.

### Fixed

- A lifecycle hook runs the definition its owner, pause state, delegation, read check, quota and fuel were checked against, and an invocation runs the definition whose kind and fuel limit were checked. A definition deployed after that lookup takes effect on the next call or write (a hook then runs under its own owner).

### Fixed

- An `llm` completion made by a verb deployed to run as its owner is gated by, and counted against, the egress quota of the real caller rather than the owner.

### Compatibility

- The `rest-act:plugin@0.1.0` WIT package is frozen from this release. New capabilities arrive as additions to the same package, so a component built against it keeps linking. A breaking change needs a new package version.

### Known limits

- The specification is an Internet-Draft. It has not been submitted to the IETF and can change, so the protocol core is not stable yet.
- The full test suite runs on x86-64 Linux. The arm64 Linux and macOS archives are built on their own platforms, and the host archives are smoke-tested there. Other platforms, Intel Macs included, build from source untested, and Windows is not supported.
- Nobody outside the project has audited the sandbox. The host, Wasmtime, the two runner components and any native verbs an embedder registers are in the trusted base, and process isolation is not a second sandbox. The limits page in the documentation (`docs/project/limits.md` in the source tree) has the details.
- Storage and egress quotas are counted per process, so with several nodes the effective cap is the configured value times the node count.
