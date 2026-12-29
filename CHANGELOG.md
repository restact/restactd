# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

First public release of restactd, the reference host for the REST:ACT protocol. Clients store data in objects, each with its own URL, and attach small programs called verbs that run in a WebAssembly sandbox and are called over HTTP. The release also includes the `restact` command line client, the `restact mcp` bridge, a Rust SDK, the `restact-conformance` runner and plugins for AI coding agents. The project is pre-1.0 and the HTTP surface may still change. See the [documentation](docs/README.md) and the [quick start](docs/start/quickstart.md).

### Added

- **Objects:** `GET`, `PUT` and `DELETE /act/<object>` read and write data at its own URL. Properties hold any JSON value except `null`, which removes a property. A non-JSON body is stored as a binary value, and `ETag` with `If-Match` guards concurrent writes. `GET /act` lists, filters and pages the objects you may read; follow the page token until there is none, because a page can be short.
- **Verbs:** `POST /act/modules` deploys a verb on an object or a route pattern. A function answers `GET /act/<object>:<verb>` and cannot write; an action answers `POST`. A new verb is callable by its owner only until you widen its policy, and its code has a history you can roll back.
- **Languages:** a verb is a `wasm32-wasip2` component from any toolchain, or JavaScript or Python source that a shared runner interprets. Both runners ship with the server. Verbs can declare JSON Schemas for input and output.
- **Capabilities:** a verb can read the caller's identity, read, write, query and delete object data, call other verbs under one shared budget, publish events and ask a model for a completion. `object` and `compose` are granted unless denied; publishing and model calls need `event=allow` and `llm=allow` at deploy.
- **Caller identity:** a verb sees a keyed name for the caller that differs between verb owners, not the real subject, unless the operator sets `RESTACT_IDENTITY_DISCLOSE_REAL`.
- **Running as owner and calling others:** a verb runs with the caller's authority unless deployed with `runs_as=owner`. Under an owner's authority, and in hooks, schedules and subscriptions, another verb runs only if its owner wrote its current code with their own credential.
- **HTTP-shaped verbs:** a verb deployed with `http=true` reads declared request headers and query parameters and sets its status, content type, `Location` and a few other headers. With `verify` it accepts only signed webhook deliveries from GitHub, Stripe, Slack or Standard Webhooks senders. See the [webhook guide](docs/guides/webhooks.md).
- **Presentation and playground:** a function can return a declarative UI document (`application/vnd.restact.ui+json`) for a client to draw, and `make playground` serves a static page that lists what a server offers, runs a self-check and lets you try starter verbs.
- **Accessors and hooks:** verbs named `get`, `list`, `update`, `set`, `create` or `delete` can take over an object's reads and writes. `onCreate`, `onChange` and `onDelete` hooks run after data changes.
- **Access rules:** an object or verb can carry a policy naming who may use it, by subject, role, group, scope, claim or a property of the object. A verb's policy can also admit the readers of an object. With authentication on, an object without a `$policy` can be read by its owner only, unless a folder above it shares its readers. An object that `anonymous` owns, such as a seed or one written while the server was open, can be read by everyone. Properties can have their own access lists. See [access control](docs/concepts/access-control.md).
- **Creation and authorship limits:** operators can restrict who creates objects, schedules and subscriptions, and whose code may run with a signed-in caller's authority.
- **Sign-in and tokens:** HS256 bearer tokens, OIDC with JWKS verification, or a trusted identity header set by a proxy. With none configured the server is open. Once one is, anonymous callers cannot deploy verbs or write object data directly; they can still read what is public and call public verbs. HS256 tokens must expire, at most 7 days ahead by default.
- **Delegation:** with an HS256 secret configured, read-only path-scoped tokens, grants that let an agent act for you (read-only unless you ask for write) and token exchange. A request can also limit what its own call tree may write with `Restact-Write-Scope`; hooks it sets off are not limited.
- **Secrets and outbound calls:** secret values are written with `:seal` on a configured mount and are never returned. Verbs have no network access; outbound calls go only to destinations on the operator's allowlist, with the host holding the credentials. See [outbound calls](docs/guides/egress.md).
- **Events and schedules:** clients follow an object's events over server-sent events, and registered schedules and subscriptions run verbs. The object's owner decides who may publish to its topic.
- **Long and repeated calls:** `Prefer: respond-async` returns an operation to poll, and `Idempotency-Key` keeps a retried action from running twice. An anonymous caller's `Idempotency-Key` is always ignored, and where authentication is on `respond-async` needs a signed-in caller too.
- **Discovery and errors:** `/.well-known/restact` lists optional features and the verbs the caller may see, `/openapi.json` describes the live server, and errors are problem documents. A query parameter that a verb, object, listing or deploy request does not accept is refused with `400`.
- **Storage and PostgreSQL:** data is in memory until you set `RESTACT_DATA_DIR`; the container images set it to `/data`. The filesystem store is durable and supports checkpoints. The `-full` build adds PostgreSQL, so several nodes can share one database, and OpenBao for secrets.
- **Isolation and limits:** calls are metered for compute, time and memory, a verb can ask for more at deploy up to the operator's ceilings, and a call that overruns its time limit commits none of the writes it was still holding. `RESTACT_ISOLATION=process` runs each call in its own worker process, confined on Linux with Landlock and seccomp. Connections, request bodies and concurrency are bounded per node: a connection over the cap is closed, and a request over a limit gets `429` or `503`, usually with `Retry-After`.
- **Network defaults:** the server binds to loopback, checks the `Host` header and refuses cross-origin writes. The container images listen on all interfaces but accept only `localhost` as the host name until you set others. To listen elsewhere, set the allowed host names and configure authentication.
- **MCP:** `restact mcp` serves a server's verbs as MCP tools over stdio or HTTP, with built-in deploy and data tools, and admin, registration and file tools you can switch on. By default it keeps actions written by other people from writing with your token. The server can also mount its own `/mcp` endpoint with `RESTACT_MCP=1`.
- **Client:** `restact` keeps named server contexts, deploys, calls and removes verbs, reads and writes objects, follows events, manages grants and runs admin operations. See [the CLI guide](docs/cli.md).
- **SDK and embedding:** `restact-sdk` lets you write a verb as a Rust trait and build it with plain `cargo build`; editor types cover JavaScript and Python. restactd is also a library: an application can add native verbs, routes and site checks. See [building applications](docs/building-applications.md).
- **Conformance:** `restact-conformance` tests any server against the required behaviour and each optional feature it advertises.
- **Agent plugins:** the `restact-client` and `restact-builder` plugins work with Claude Code, Codex CLI and Cursor. See [plugins](plugins/README.md).
- **Operations and telemetry:** health and readiness probes, access log, per-tenant quotas, offline checkpoint, restore and ownership transfer, and a command that blocks one subject on every node without a restart. No telemetry is sent by default; the `-full` build can export OpenTelemetry.
- **Release artifacts:** archives of the server, client and conformance runner for Linux (x86-64 and arm64) and Apple silicon macOS, a runners archive (including a wasm-runner for hosts that embed it), a docs archive, checksums, provenance attestations, SBOMs and two container images at `ghcr.io/restact/restactd`. Apache-2.0; contributions need a DCO sign-off. See [install](docs/start/install.md).

### Upgrading from a release candidate

0.1.0 reads a filesystem data directory or snapshot written by v0.1.0-rc.2 or v0.1.0-rc.3, and refuses one written by v0.1.0-rc.1. The steps below are for v0.1.0-rc.1 and v0.1.0-rc.2; coming from v0.1.0-rc.3 you need none of them. The full list of differences between candidates is in [the changelog at the last candidate's tag](https://github.com/restact/restactd/blob/v0.1.0-rc.3/CHANGELOG.md).

- **Data:** back up first. From rc.1 with a filesystem store, save what you need over HTTP with rc.1 and start on an empty directory. On PostgreSQL, a migration runs at boot when you come from rc.1 or rc.2, and it cannot be undone.
- **Verbs:** deploy every JavaScript and Python verb again, and rebuild compiled verbs that import `llm` or `request.api-root`; call `apiRoot()` from `host` instead. Upload again any component the newer Wasmtime refuses.
- **Deploy scripts:** send `kind` and the code's `Content-Type`, add `event=allow`, `llm=allow` and `invoker=1` where a verb needs them, and declare `produces=application/json` on compiled or native verbs that return JSON to MCP clients.
- **Policies:** give each `$policy` a `read` list, share collections that others must read (the owners of hooks on them included), remove `"inherit": true` unless `RESTACT_POLICY_INHERITANCE` is on, create an object with a `publish` rule before others' verbs publish to it, and add accounts whose `runs_as=owner` verbs call your invoker verbs to `invokerVia`.
- **Properties:** list overlapping declarations with `GET …:verb/history` and check who may read and write those properties, because an overlap can now let more callers reach a value. Do not rely on catching a refused `final` or `acl` write, which now ends the call.
- **HTTP clients:** drop undeclared query parameters, page until there is no token (in verbs that call `query` too), do not send `If-Match` with a function's weak `ETag`, retry `request-in-flight`, and read `restact_failure` instead of parsing a failure's `detail`.
- **Management tools:** `PUT …:verb/code` on an inherited verb creates your own copy; deploy or save code before setting a policy there.
- **Strict object binding:** delete an object's verbs that run as their owner or read the invoker before deleting the object.
- **Secrets:** write values with `:seal`, rename any verb called `seal`, store `connectors` and `verifiers` lists on each reference, and move and rotate any secret stored below a secret reference.
- **MCP clients:** use `call_function` or `call_action` for `invoke_verb`, pass `name` to `get_operation`, send only listed arguments, and treat a bad credential as an HTTP error. Keep a grant or a stored token in a bridge context, not both.
- **Rust embedders:** adapt to `object_get` and `real_invoker` returning `Result`, `VerbKind::parse`, and the new fields of `Preconditions` and `NativeVerbSpec`.

### Compatibility

- The `rest-act:plugin@0.1.0` WIT package is frozen from the first release that is not a release candidate. New capabilities arrive as additions to the same package, so a component built against it keeps linking. A breaking change needs a new package version.
- Before 1.0, management and admin routes, descriptor fields, the Rust embedding API and configuration names can change. Clients should check the feature tokens in discovery. See [stability](docs/project/stability.md).
- Stored data is not migrated between filesystem layouts, PostgreSQL migrations only move forward and downgrades are not supported. Only the latest release gets fixes.

### Known limits

- The specification is a set of drafts in the Internet-Draft format. They have not been submitted to the IETF or adopted as standards and can change, so the protocol core is not stable yet.
- The full test suite runs on x86-64 Linux. The arm64 Linux and macOS archives are built on their own platforms, and the host archives are smoke-tested there. Other platforms, Intel Macs included, build from source untested, and Windows is not supported. The macOS binaries are unsigned.
- Nobody outside the project has audited the sandbox. The host, Wasmtime, the two runner components and any native verbs an embedder registers are in the trusted base, and process isolation is not a second sandbox. See [limits](docs/project/limits.md).
- Egress quotas are counted per process, so with several nodes the effective cap is the configured value times the node count.
- The only outbound call an uploaded verb can make is a model completion through `llm`; other calls with stored credentials need Rust code that embeds restactd.
- Process isolation starts a process and an engine for every call, needs a durable store, and by default refuses to start on macOS or without Landlock.
