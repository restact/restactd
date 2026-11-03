# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

First public release of restactd, the reference host for the REST:ACT protocol, with the `restact` client and the rest of the tooling around it. The project is pre-1.0 and the HTTP surface may still change.

### Added

- The protocol. A client calls a function with `GET /v1/<object>:<verb>` and an action with `POST /v1/<object>:<verb>`, reads and writes an object's data with `GET` and `PUT /v1/<object>`, and learns what a server offers from the discovery document at `/.well-known/restact`. Errors are problem documents. Optional features are advertised in discovery and a client uses only what it finds there. The host also serves a generated OpenAPI 3.1 document of its live surface at `/openapi.json`, and can merge an operator-written base document into it.
- The reference host, `restactd`, written in Rust. Each call runs in Wasmtime under fuel, wall-clock and memory limits (200,000,000 fuel, 2 s and 32 MiB by default, clamped by operator ceilings), and a call that spends one is cut off with `429`, `408` or `507`. Two executor backends are available, in-process and a per-request worker process (`RESTACT_ISOLATION=process`). Calls compose under one shared budget and run as the caller.
- Three verb tiers. Verbs are WebAssembly components for `wasm32-wasip2`, so any toolchain that targets the published WIT package can produce one. JavaScript verbs are uploaded as source and interpreted by a shared QuickJS runner component, and Python verbs by a shared monty runner component, with no per-upload compilation. Both runners ship in the host archive.
- Capabilities. A verb reaches only the interfaces it imports. `identity` reads the caller, `object` reads and writes the data of the object the verb is bound to and other objects by path, and runs a paged, ACL-filtered `query`. `compose` calls another verb, `event` publishes to a topic, and `llm` asks for one bounded model completion through an owner-governed connector. No interface opens a socket, and outbound calls go only to destinations on the operator's allowlist, with credentials held by the host.
- Object data as a noun: typed properties, property inheritance, per-object policy, binary values stored as content-addressed blobs, conditional requests with `ETag`, lifecycle hooks (`onCreate`, `onChange`, `onDelete`), schedules and topic subscriptions registered as resources, server-sent events, and an optional atomic-invocation consistency mode.
- Two storage backends. The filesystem backend is durable, holds an exclusive lock on its data directory, and supports checkpoints. The PostgreSQL backend, in the `-full` build, lets several nodes share one database and refuses plaintext connections unless an operator opts in. Without either, data lives in memory.
- Authentication and authorization. HS256 bearer tokens, OIDC with JWKS verification (RS256 and ES256), and a trusted identity header for a proxy that sets one. Roles, scopes, groups and claims reach verbs through `identity`. Once any authentication is configured, anonymous callers cannot write. A delegation model covers sub-tokens, grants and token exchange. `restactd token mint` signs a test token.
- Transport and operator controls. A `Host` allowlist, cross-origin refusal for unsafe methods and `/mcp`, request body deadlines, per-tenant quotas, a loopback bind by default, an optional access log, `/healthz` and `/readyz`, and OpenTelemetry export and an OpenBao secrets backend in the `-full` build.
- The `restact` command line client. It keeps named server contexts, deploys, calls and removes verbs, reads and writes object data, lists what a server holds, follows events, shows verb history and rolls a verb back, and runs admin operations.
- `restact mcp`, an MCP server over stdio or Streamable HTTP that turns a server's discovered verbs into tools, with built-in deploy, admin and blob tools. The host can also mount an MCP endpoint at `/mcp` with `RESTACT_MCP=1`.
- The `restact-sdk` Rust crate, for writing verbs as a trait implementation built with plain `cargo build --target wasm32-wasip2`, and example verbs in Rust, JavaScript and Python.
- Agent plugins. `restact-client` and `restact-builder` are Claude Code plugins in this repository's marketplace, with the same skills installable for Codex CLI and Cursor.
- `restact-conformance`, a black-box test runner that reads a server's discovery document and checks the required behavior plus each optional feature the server advertises, against any compliant server.
- Release artifacts: `restactd`, `restactd-full`, `restact` and `restact-conformance` archives for Linux (x86-64 and arm64) and Apple-silicon macOS, a runners archive, a documentation archive, `checksums.txt`, and slim and `-full` container images at `ghcr.io/stackumi/restactd`.
- A `LICENSE` file: restactd is licensed under Apache-2.0, and contributions need a Developer Certificate of Origin sign-off.

### Known limits

- The `rest-act:plugin@0.1.0` WIT package is not frozen. It freezes at outside adoption, or earlier if a maintainer declares it.
- The specification is an Internet-Draft that has not been submitted to the IETF, and the HTTP surface outside the protocol core and the optional features can still change.
- restactd is built and tested on x86-64 Linux. Other platforms build from source untested, and Windows is not supported.
- Nobody outside the project has audited the sandbox. The host, Wasmtime and the two runner components are in the trusted base.
- Storage and egress quotas are counted per process, so with several nodes the effective cap is the configured value times the node count.
